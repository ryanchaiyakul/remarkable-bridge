# remarkable-bridge

Real-time programmatic bridge between a **reMarkable Paper Pro** and your computer over a single SSH connection.

## Quickstart

1. Copy `.env.example` to `.env` and fill in your tablet's IP (USB-C or Wi-Fi) and Developer Mode SSH password:

   ```bash
   cp .env.example .env
   ```

2. Install host dependencies (`uv`, Python 3.11+):

   ```bash
   cd host && uv sync
   ```

3. Use `Bridge` and `Canvas` directly from Python:

   ```python
   from remarkable_bridge import Bridge, Canvas

   with Bridge.connect(allow_write=True, allow_screen=True) as rm:
       with rm.using_tool("pen2"):
           c = (
               Canvas()
               .text("Hello Paper Pro!", x=60, y=100, font="times", size=34)
               .rect(60, 170, 240, 290)
               .arrow(255, 230, 325, 230)
               .circle(400, 230, 60)
           )
           rm.draw(c)
   ```

   Run with `uv`:

   ```bash
   uv run --project host --env-file .env python3 your_script.py
   ```

## Building the Device Binary

Requires `rustup`, the `aarch64-unknown-linux-musl` target, and [`cargo-zigbuild`](https://github.com/rust-cross/cargo-zigbuild):

```bash
cd device
cargo zigbuild --release -p rm-bridge-daemon --target aarch64-unknown-linux-musl
```

## Layout

```text
remarkable-bridge/
├── device/         # Static Rust aarch64-musl daemon + Kani-verified no_std core
├── host/           # Python (uv + paramiko) library & optional MCP server
├── fixtures/       # 35 curated RGB332/gray UI snapshots + manifest.json
└── docs/           # MkDocs Material documentation
```

See [docs/index.md](docs/index.md) for full documentation.
