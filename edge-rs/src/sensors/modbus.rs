//! Modbus RTU register reads (functions 0x03 and 0x04) over RS-485.

use super::Poller;
use crate::model::{Fault, ReadResult};
use serde::Deserialize;
use serialport::{ClearBuffer, SerialPort};
use std::collections::BTreeMap;
use std::io::Read;
use std::time::Duration;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Register {
    pub bus: String,
    pub slave_id: u8,
    pub register: u16,
    #[serde(default = "holding")]
    pub register_type: String,
    #[serde(default = "one")]
    pub count: u16,
    #[serde(default = "int16")]
    pub datatype: String,
    #[serde(default = "unit_scale")]
    pub scale: f64,
    #[serde(default)]
    pub offset: f64,
    #[serde(default = "big")]
    pub word_order: String,
    /// Line speed of the bus. Every register on one bus must agree.
    #[serde(default = "baud")]
    pub baud: u32,
    /// "4-20mA" when the register holds the raw loop current in microamps
    /// (the Waveshare analogue module). Enables NAMUR NE43 loop-fault checks
    /// on the raw value before scaling.
    #[serde(default)]
    pub signal: Option<String>,
}

fn holding() -> String {
    "holding".into()
}
fn one() -> u16 {
    1
}
fn int16() -> String {
    "int16".into()
}
fn unit_scale() -> f64 {
    1.0
}
fn big() -> String {
    "big".into()
}
fn baud() -> u32 {
    9600
}

/// NAMUR NE43: below 3.6 mA or above 21 mA the transmitter or loop has failed.
pub const LOOP_LOW_UA: f64 = 3600.0;
pub const LOOP_HIGH_UA: f64 = 21000.0;

pub fn crc16(data: &[u8]) -> u16 {
    data.iter().fold(0xFFFF, |mut crc, &byte| {
        crc ^= u16::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xA001
            } else {
                crc >> 1
            };
        }
        crc
    })
}

pub fn request(slave: u8, function: u8, address: u16, count: u16) -> [u8; 8] {
    let [ah, al] = address.to_be_bytes();
    let [ch, cl] = count.to_be_bytes();
    let mut frame = [slave, function, ah, al, ch, cl, 0, 0];
    let [lo, hi] = crc16(&frame[..6]).to_le_bytes();
    frame[6] = lo;
    frame[7] = hi;
    frame
}

/// Reads one reply from the stream and returns the registers.
pub fn read_response(
    port: &mut (impl Read + ?Sized),
    slave: u8,
    function: u8,
    count: u16,
) -> Result<Vec<u16>, Fault> {
    let silent = |e: std::io::Error| Fault::new("NO REPLY", format!("slave {slave}: {e}"));
    let mut frame = vec![0u8; 3];
    port.read_exact(&mut frame).map_err(silent)?;
    let exception = frame[1] == function | 0x80;
    let data_len = usize::from(count) * 2;
    if frame[0] != slave
        || (!exception && (frame[1] != function || usize::from(frame[2]) != data_len))
    {
        return Err(Fault::new(
            "BAD DATA",
            format!("unexpected reply header {frame:02X?}"),
        ));
    }
    // An exception reply is 5 bytes; a data reply is header + data + CRC.
    let rest = if exception { 2 } else { data_len + 2 };
    frame.resize(3 + rest, 0);
    port.read_exact(&mut frame[3..]).map_err(silent)?;
    let body = frame.len() - 2;
    if crc16(&frame[..body]).to_le_bytes() != frame[body..] {
        return Err(Fault::new(
            "BAD CRC",
            format!("slave {slave}: checksum mismatch"),
        ));
    }
    if exception {
        return Err(Fault::new(
            "BAD REG",
            format!(
                "slave {slave} rejected the request with exception {}",
                frame[2]
            ),
        ));
    }
    Ok(frame[3..body]
        .chunks(2)
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect())
}

pub fn decode(registers: &[u16], map: &Register) -> ReadResult {
    let wide = || -> Option<u32> {
        let (&a, &b) = (registers.first()?, registers.get(1)?);
        let (high, low) = if map.word_order == "little" {
            (b, a)
        } else {
            (a, b)
        };
        Some(u32::from(high) << 16 | u32::from(low))
    };
    let raw = match (map.datatype.as_str(), map.count) {
        ("int16", 1) => registers.first().map(|&r| f64::from(r as i16)),
        ("uint16", 1) => registers.first().map(|&r| f64::from(r)),
        ("int32", 2) => wide().map(|v| f64::from(v as i32)),
        ("uint32", 2) => wide().map(f64::from),
        ("float32", 2) => wide().map(|v| f64::from(f32::from_bits(v))),
        _ => None,
    };
    let raw = raw.ok_or_else(|| {
        Fault::new(
            "BAD MAP",
            format!("unsupported datatype {} x{}", map.datatype, map.count),
        )
    })?;
    if map.signal.as_deref() == Some("4-20mA") {
        if raw < LOOP_LOW_UA {
            return Err(Fault::new(
                "LOOP LOW",
                format!("{:.2} mA: loop open or transmitter failed", raw / 1000.0),
            ));
        }
        if raw > LOOP_HIGH_UA {
            return Err(Fault::new(
                "LOOP HI",
                format!("{:.2} mA: loop shorted or transmitter failed", raw / 1000.0),
            ));
        }
    }
    Ok(raw * map.scale + map.offset)
}

/// Function code for a register type, or why the map entry is unusable.
pub fn function_for(map: &Register) -> Result<u8, Fault> {
    // Address 0 is broadcast: no device ever answers it.
    if map.slave_id == 0 || map.slave_id > 247 {
        return Err(Fault::new(
            "NOT SET",
            format!(
                "slave_id {} is not a device address; run `airthra-edge discover` and set it in modbus_map.json",
                map.slave_id
            ),
        ));
    }
    if !(1..=2).contains(&map.count) {
        return Err(Fault::new(
            "BAD MAP",
            format!("count {} is unsupported", map.count),
        ));
    }
    match map.register_type.as_str() {
        "holding" => Ok(0x03),
        "input" => Ok(0x04),
        other => Err(Fault::new("BAD MAP", format!("register_type {other}"))),
    }
}

/// Bus silence between frames: 3.5 characters of 11 bits, at least 1.75 ms.
pub fn frame_gap(baud: u32) -> Duration {
    let chars = Duration::from_secs_f64(3.5 * 11.0 / f64::from(baud.max(1200)));
    chars.max(Duration::from_micros(1750))
}

fn port_fault(e: impl std::fmt::Display) -> Fault {
    Fault::new("NO PORT", e.to_string())
}

/// One request/reply exchange on an open port.
pub fn transact(
    port: &mut dyn SerialPort,
    baud: u32,
    slave: u8,
    function: u8,
    address: u16,
    count: u16,
) -> Result<Vec<u16>, Fault> {
    std::thread::sleep(frame_gap(baud));
    // Drop any late bytes from an earlier, timed-out exchange.
    port.clear(ClearBuffer::Input).map_err(port_fault)?;
    port.write_all(&request(slave, function, address, count))
        .map_err(port_fault)?;
    read_response(port, slave, function, count)
}

/// Writes one relay coil (function 0x05) and checks the module's echo.
pub fn write_coil(
    port: &mut dyn SerialPort,
    baud: u32,
    slave: u8,
    coil: u16,
    on: bool,
) -> Result<(), Fault> {
    let frame = request(slave, 0x05, coil, if on { 0xFF00 } else { 0x0000 });
    send_and_check_echo(port, baud, &frame)
}

/// Writes one holding register (function 0x06) and checks the device's echo.
pub fn write_register(
    port: &mut dyn SerialPort,
    baud: u32,
    slave: u8,
    address: u16,
    value: u16,
) -> Result<(), Fault> {
    let frame = request(slave, 0x06, address, value);
    send_and_check_echo(port, baud, &frame)
}

fn send_and_check_echo(port: &mut dyn SerialPort, baud: u32, frame: &[u8; 8]) -> Result<(), Fault> {
    std::thread::sleep(frame_gap(baud));
    port.clear(ClearBuffer::Input).map_err(port_fault)?;
    port.write_all(frame).map_err(port_fault)?;
    check_coil_echo(port, frame)
}

/// Reads the reply to a single write (0x05 or 0x06): an exact echo, or an exception.
pub fn check_coil_echo(port: &mut (impl Read + ?Sized), frame: &[u8; 8]) -> Result<(), Fault> {
    let silent = |e: std::io::Error| Fault::new("NO REPLY", format!("slave {}: {e}", frame[0]));
    let mut echo = [0u8; 8];
    port.read_exact(&mut echo[..5]).map_err(silent)?;
    if echo[0] == frame[0] && echo[1] == frame[1] | 0x80 {
        if crc16(&echo[..3]).to_le_bytes() != echo[3..5] {
            return Err(Fault::new("BAD CRC", "exception reply checksum mismatch"));
        }
        return Err(Fault::new(
            "BAD REG",
            format!(
                "slave {} rejected the write with exception {}",
                frame[0], echo[2]
            ),
        ));
    }
    port.read_exact(&mut echo[5..]).map_err(silent)?;
    if echo != *frame {
        return Err(Fault::new(
            "BAD DATA",
            format!("echo {echo:02X?} does not match the request"),
        ));
    }
    Ok(())
}

/// Opens a Modbus RTU serial line (8N1).
pub fn open(path: &str, baud: u32) -> Result<Box<dyn SerialPort>, Fault> {
    serialport::new(path, baud)
        .timeout(Duration::from_millis(300))
        .open()
        .map_err(|e| Fault::new("NO PORT", format!("{path}: {e}")))
}

/// Registers of one device read together: the Waveshare module's channels
/// cost one exchange instead of one each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub slave: u8,
    pub function: u8,
    pub start: u16,
    pub count: u16,
}

/// Largest block read in one exchange, and the largest unused gap bridged.
const MAX_BLOCK: u16 = 32;
const MAX_GAP: u16 = 4;

/// Groups the usable map entries into as few contiguous reads as possible.
pub fn plan(registers: &BTreeMap<String, Register>) -> Vec<Block> {
    let mut spans: Vec<(u8, u8, u16, u16)> = registers
        .values()
        .filter_map(|r| Some((r.slave_id, function_for(r).ok()?, r.register, r.count)))
        .collect();
    spans.sort_unstable();
    let mut blocks: Vec<Block> = Vec::new();
    for (slave, function, start, count) in spans {
        let end = start.saturating_add(count);
        if let Some(last) = blocks.last_mut() {
            let last_end = last.start.saturating_add(last.count);
            if last.slave == slave
                && last.function == function
                && start <= last_end.saturating_add(MAX_GAP)
                && end.saturating_sub(last.start) <= MAX_BLOCK
            {
                last.count = last.count.max(end - last.start);
                continue;
            }
        }
        blocks.push(Block {
            slave,
            function,
            start,
            count,
        });
    }
    blocks
}

type Key = (u8, u8, u16);

pub struct Bus {
    path: String,
    baud: u32,
    registers: BTreeMap<String, Register>,
    blocks: Vec<Block>,
    port: Option<Box<dyn SerialPort>>,
    /// Register values (or the fault) from this cycle's block reads.
    values: BTreeMap<Key, Result<u16, Fault>>,
    /// Relay coils the interlocks want, written at the start of every cycle.
    outputs: Option<crate::interlock::SharedOutputs>,
}

impl Bus {
    pub fn new(path: String, registers: BTreeMap<String, Register>) -> Self {
        let baud = registers.values().map(|r| r.baud).max().unwrap_or(9600);
        let blocks = plan(&registers);
        Bus {
            path,
            baud,
            registers,
            blocks,
            port: None,
            values: BTreeMap::new(),
            outputs: None,
        }
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    /// Makes this bus write the interlocks' relay coils every cycle. The relay
    /// module shares the adapter with the analog module, and only one thread
    /// may hold the port, so the writes happen here.
    pub fn with_outputs(mut self, outputs: crate::interlock::SharedOutputs) -> Self {
        self.outputs = Some(outputs);
        self
    }

    fn write_outputs(&mut self) {
        let Some(outputs) = self.outputs.clone() else {
            return;
        };
        let (slave, desired) = {
            let o = outputs.lock().unwrap_or_else(|e| e.into_inner());
            (o.slave, o.desired.clone())
        };
        if desired.is_empty() {
            return;
        }
        let mut error = None;
        for (coil, on) in desired {
            let mut result = Err(Fault::new("NO PORT", self.path.clone()));
            for _ in 0..2 {
                if self.port.is_none() {
                    match open(&self.path, self.baud) {
                        Ok(p) => self.port = Some(p),
                        Err(f) => {
                            result = Err(f);
                            break;
                        }
                    }
                }
                let Some(port) = self.port.as_mut() else {
                    break;
                };
                result = write_coil(port.as_mut(), self.baud, slave, coil, on);
                match &result {
                    Ok(()) => break,
                    Err(f) if f.short == "NO PORT" => self.port = None,
                    Err(_) => {}
                }
            }
            if let Err(f) = result {
                error = Some(format!("relay {}: {} {}", coil + 1, f.short, f.detail));
            }
        }
        let mut o = outputs.lock().unwrap_or_else(|e| e.into_inner());
        match error {
            None => {
                o.last_ok = Some(std::time::Instant::now());
                o.last_error = None;
            }
            Some(e) => o.last_error = Some(e),
        }
    }

    /// One exchange with a retry: RS-485 noise usually costs a single frame.
    fn exchange(
        &mut self,
        slave: u8,
        function: u8,
        start: u16,
        count: u16,
    ) -> Result<Vec<u16>, Fault> {
        let mut last = Fault::new("NO PORT", self.path.clone());
        for _ in 0..2 {
            if self.port.is_none() {
                self.port = Some(open(&self.path, self.baud)?);
            }
            let Some(port) = self.port.as_mut() else {
                continue;
            };
            match transact(port.as_mut(), self.baud, slave, function, start, count) {
                Ok(v) => return Ok(v),
                Err(f) if f.short == "BAD REG" => return Err(f),
                Err(f) => {
                    if f.short == "NO PORT" {
                        self.port = None; // adapter unplugged: reopen
                    }
                    last = f;
                }
            }
        }
        Err(last)
    }

    fn store(
        &mut self,
        slave: u8,
        function: u8,
        start: u16,
        count: u16,
        result: Result<Vec<u16>, Fault>,
    ) {
        for i in 0..count {
            let value = match &result {
                Ok(words) => words
                    .get(usize::from(i))
                    .copied()
                    .ok_or_else(|| Fault::new("BAD DATA", "short reply")),
                Err(f) => Err(f.clone()),
            };
            self.values.insert((slave, function, start + i), value);
        }
    }
}

impl Poller for Bus {
    fn name(&self) -> String {
        format!("modbus {}", self.path)
    }

    fn sensor_ids(&self) -> Vec<String> {
        self.registers.keys().cloned().collect()
    }

    fn refresh(&mut self) {
        // Interlock commands go first, ahead of the slower reads.
        self.write_outputs();
        self.values.clear();
        for block in self.blocks.clone() {
            let Block {
                slave,
                function,
                start,
                count,
            } = block;
            match self.exchange(slave, function, start, count) {
                // A gap in the block may be an address the device rejects:
                // fall back to reading each mapped register on its own.
                Err(f) if f.short == "BAD REG" && count > 1 => {
                    let wanted: Vec<(u16, u16)> = self
                        .registers
                        .values()
                        .filter(|r| {
                            r.slave_id == slave
                                && function_for(r).ok() == Some(function)
                                && r.register >= start
                                && r.register < start + count
                        })
                        .map(|r| (r.register, r.count))
                        .collect();
                    for (at, n) in wanted {
                        let single = self.exchange(slave, function, at, n);
                        self.store(slave, function, at, n, single);
                    }
                }
                result => self.store(slave, function, start, count, result),
            }
        }
    }

    fn read(&mut self, sensor_id: &str) -> ReadResult {
        let map = self
            .registers
            .get(sensor_id)
            .ok_or_else(|| Fault::new("NOT SET", "unknown sensor"))?;
        let function = function_for(map)?;
        let mut words = Vec::with_capacity(usize::from(map.count));
        for i in 0..map.count {
            match self.values.get(&(map.slave_id, function, map.register + i)) {
                Some(Ok(word)) => words.push(*word),
                Some(Err(fault)) => return Err(fault.clone()),
                None => return Err(Fault::new("NO REPLY", "not read this cycle")),
            }
        }
        decode(&words, map)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(datatype: &str, count: u16, scale: f64, offset: f64) -> Register {
        serde_json::from_value(serde_json::json!({
            "bus": "x", "slave_id": 1, "register": 0, "datatype": datatype,
            "count": count, "scale": scale, "offset": offset
        }))
        .unwrap()
    }

    fn reply(body: &[u8]) -> Vec<u8> {
        let mut frame = body.to_vec();
        frame.extend(crc16(body).to_le_bytes());
        frame
    }

    #[test]
    fn builds_the_standard_request_frame() {
        assert_eq!(
            request(1, 3, 0, 1),
            [0x01, 0x03, 0x00, 0x00, 0x00, 0x01, 0x84, 0x0A]
        );
    }

    #[test]
    fn reads_data_exception_and_corruption() {
        let ok = reply(&[1, 4, 2, 0x2E, 0xE0]);
        assert_eq!(
            read_response(&mut ok.as_slice(), 1, 4, 1).unwrap(),
            vec![12000]
        );
        let exception = reply(&[1, 0x83, 2]);
        assert_eq!(
            read_response(&mut exception.as_slice(), 1, 3, 1)
                .unwrap_err()
                .short,
            "BAD REG"
        );
        let mut bad = ok.clone();
        bad[4] ^= 1;
        assert_eq!(
            read_response(&mut bad.as_slice(), 1, 4, 1)
                .unwrap_err()
                .short,
            "BAD CRC"
        );
        assert_eq!(
            read_response(&mut [].as_slice(), 1, 4, 1)
                .unwrap_err()
                .short,
            "NO REPLY"
        );
        assert_eq!(
            read_response(&mut ok.as_slice(), 2, 4, 1)
                .unwrap_err()
                .short,
            "BAD DATA"
        );
    }

    #[test]
    fn decodes_types_and_scales_waveshare_microamps() {
        // 12 mA on a 1..25 % oxygen channel is mid-scale.
        let o2 = decode(&[12000], &map("int16", 1, 0.0015, -5.0)).unwrap();
        assert!((o2 - 13.0).abs() < 1e-9);
        assert_eq!(decode(&[0xFFFF], &map("int16", 1, 1.0, 0.0)).unwrap(), -1.0);
        assert_eq!(
            decode(&[0x3FC0, 0], &map("float32", 2, 1.0, 0.0)).unwrap(),
            1.5
        );
        assert!(decode(&[1], &map("float32", 2, 1.0, 0.0)).is_err());
    }

    #[test]
    fn namur_loop_faults_are_caught_before_scaling() {
        let mut m = map("uint16", 1, 0.0015, -5.0);
        m.signal = Some("4-20mA".into());
        assert_eq!(decode(&[0], &m).unwrap_err().short, "LOOP LOW");
        assert_eq!(decode(&[3500], &m).unwrap_err().short, "LOOP LOW");
        assert_eq!(decode(&[22500], &m).unwrap_err().short, "LOOP HI");
        assert!((decode(&[3900], &m).unwrap() - 0.85).abs() < 1e-9);
    }

    #[test]
    fn plans_one_block_per_device_span() {
        let mut regs = BTreeMap::new();
        for (name, slave, reg) in [
            ("a", 1, 0),
            ("b", 1, 1),
            ("c", 1, 9),
            ("d", 3, 0),
            ("e", 0, 0),
        ] {
            let mut r = map("int16", 1, 1.0, 0.0);
            r.slave_id = slave;
            r.register = reg;
            regs.insert(name.to_string(), r);
        }
        let block = |slave, start, count| Block {
            slave,
            function: 3,
            start,
            count,
        };
        assert_eq!(
            plan(&regs),
            vec![block(1, 0, 2), block(1, 9, 1), block(3, 0, 1)]
        );
    }

    #[test]
    fn coil_write_checks_the_echo() {
        let frame = request(2, 5, 3, 0xFF00);
        assert!(check_coil_echo(&mut frame.as_slice(), &frame).is_ok());
        let mut exception = vec![2, 0x85, 2];
        exception.extend(crc16(&exception).to_le_bytes());
        assert_eq!(
            check_coil_echo(&mut exception.as_slice(), &frame)
                .unwrap_err()
                .short,
            "BAD REG"
        );
        let mut wrong = frame;
        wrong[5] = 1;
        assert_eq!(
            check_coil_echo(&mut wrong.as_slice(), &frame)
                .unwrap_err()
                .short,
            "BAD DATA"
        );
    }
}
