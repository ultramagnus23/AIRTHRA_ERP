---
name: airthra-guide
description: Set up, run and test AIRTHRA_ERP (machine-data platform and ERP for an FGD pilot plant: Rust edge on a Raspberry Pi, MQTT ingest, FastAPI, TimescaleDB, Next.js). Use before changing code in this repo, especially edge or ingest code.
---

# AIRTHRA_ERP: working guide

## What it is

A combined machine-data platform and ERP for flue gas desulfurisation (FGD) hardware as a service, starting with one pilot plant.

- `edge-rs/`: Rust daemon for the Raspberry Pi. Polls sensors (Modbus over RS-485, 1-Wire, UART), drives the SmartElex touchscreen HMI, keeps a local SQLite log and publishes to MQTT. Replaces the Python daemon in `edge/`.
- `ingest/`, `workers/`: MQTT ingest, KPI worker, alarm engine.
- `api/`: FastAPI (ERP, auth, RBAC, documents).
- `frontend/`: Next.js dashboard.
- `docker-compose.yml`: TimescaleDB, Mosquitto, Caddy, Grafana, MinIO.

## State

The README still says "P0 only", but the code is well past that: API, workers, frontend and the Rust edge daemon with HMI are merged (PRs 7 to 9, Aug to Nov 2026). The edge daemon is tested against simulators only, not on real hardware. `SHIPPING.md` is the record of what is done and open; `INDUSTRIAL_READINESS.md` answers the client's industrial-IoT review.

## Setup and run

Docker with Compose v2, Python 3.11+, Node, Rust (for `edge-rs/`).

```bash
cp .env.example .env
docker compose up -d
python -m venv .venv && . .venv/bin/activate && pip install -r requirements.txt
python -m alembic upgrade head
python seed/seed.py
uvicorn api.main:app --port 8000
npm run dev --prefix frontend          # dashboard on port 3000
```

## Checks CI runs

```bash
python -m alembic upgrade head && python -m alembic upgrade head      # idempotent
python -m alembic downgrade -1 && python -m alembic upgrade head      # reversible
python seed/seed.py
python workers/seed_alarm_rules.py && python workers/seed_fault_tree_rules.py && python seed/seed_hardware_components.py
python tests/p0_gate.py                      # RLS tenant isolation
python workers/kpi_worker.py --once && python workers/alarm_engine.py --once
python tests/ingest_delivery_gate.py
cd frontend && npm ci && npm run build && npx tsc --noEmit && npm run lint
cd edge-rs && cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings && cargo test --locked
```

## Rules for this repo

- Failures must be loud. Never fake `quality_flag`, never infer QC from sensor data, never swallow an exception in ingest.
- Ingest acknowledges only messages it has stored; keep `tests/ingest_delivery_gate.py` passing.
- The edge clock gate rejects a Pi that booted with a bad clock. Do not weaken it.
- Every migration must run twice cleanly and reverse cleanly.
- One plant's failure must not affect another; keep tenant isolation (RLS) intact.

## Related repos

The index of all of Chaitanya's repos, with what each does and how they connect, is at https://github.com/ultramagnus23/ultramagnus23/blob/main/.claude/skills/ultramagnus23-repos/SKILL.md.

Last checked: 16 Dec 2026. If a command here fails, trust the README and CI over this file, then fix this file in the same PR.
