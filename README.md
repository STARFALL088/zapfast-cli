# zapfast-cli

Headless CLI WhatsApp companion client built by reverse-engineering `/usr/bin/zapfast` (`zapfast-bin 0.21.3-1`) and re-implementing its underlying `whatsapp-rust` (`719f294`) protocol engine without `egui`/`winit`/GUI dependencies.

---

## Reverse Engineering Summary (`/usr/bin/zapfast`)

### Target Metadata
- Binary path: `/usr/bin/zapfast` (package: `zapfast-bin 0.21.3-1`)
- SHA-256: `9591495006b0460b5d340f7628511fb66bbf36d83d67e4298ca70c613088d6d2`
- Size: `79,206,680` bytes (~75.5 MiB)

### REA Tooling Status & Limitations
- REA MCP server was absent in-session, so REA analysis ran via `npx -y rea-agents@6.7.0`.
- `rea doctor --client antigravity --json` reported `config_drift` on `registration:antigravity` (`/home/prantor/.gemini/config/mcp_config.json`) and `ghidra` (`12.2` vs accepted `12.1.x`).
- `inspect` failed with `provider_unavailable` (`/opt/ghidra` `12.2` `unsupported_version`) — native Ghidra decompilation could not be performed.
- `inspect-binary-layout` failed with `invalid_request` (`Selected artifact exceeds 33554432 bytes: /usr/bin/zapfast`, 32 MiB cap).

### REA Evidence
- **`ev_70f7c32bd02931b2af0bba9b5d2ac97a23481ecc9cae67b5e5bbabf296b8e52c`** (`inspect-rust-binary`):
  - Format: `ELF64`, `amd64`, little-endian.
  - `auditable_metadata`: `null` (no `.dep-v0` section).
  - Inferred `rustc_commit`: `88d9e12ae178fab0fb5cc050a94da85685d449ea` at file offset `2860154`.
- **`ev_8a8a0488bb453c221d173daafc43a1d65e84163682c9bd67bdf4df9df3ec6833`** (`inspect-with-objdump` `file_headers`):
  - `elf64-x86-64`, flags `0x00000150` (`HAS_SYMS, DYNAMIC, D_PAGED`), start address `0x000000000182fc00`.
- **`ev_a67cdb18bc32d1ab4ee222aca1f5127811f4f9633fc63b5d3d362204b8f69771`** (`inspect-with-objdump` `section_headers`):
  - Standard stripped ELF section layout (`scratch/zapfast-obj-sec.json`).

### Non-REA Shell & Runtime Observations
- `/usr/bin/zapfast --help` exposes only GUI/single-instance controls: `[TARGET]`, `reload-themes`, `quit`, `--start-hidden`, `--demo-size <WxH>`, `-v/--verbose`.
- `readelf -d /usr/bin/zapfast` dynamic dependencies (`NEEDED`): `libpipewire-0.3.so.0`, `libasound.so.2`, `libstdc++.so.6`, `libgcc_s.so.1`, `libm.so.6`, `libc.so.6`, `ld-linux-x86-64.so.2`.
- Embedded Cargo crate path strings inside `/usr/bin/zapfast` identify 267 crates including:
  - `github.com/oxidezap/whatsapp-rust` @ `719f294`
  - `clap_builder-4.6.7`, `rusqlite-0.43.0`, `libsqlite3-sys-0.40.0`, `diesel-2.4.0`
  - `qrcode-0.14.1`, `mime_guess2-2.3.1`, `tokio-1.53.3`, `ureq-3.5.0`
  - `zbus-secret-service-keyring-store-1.0.1`, `fastframe_instance`, `egui`, `winit`
- Local ZapFast profile & IPC layout on disk:
  - `~/.config/zapfast/`: `accounts.json`, `settings.json`, `themes/`
  - `~/.local/state/zapfast/accounts/1/`: `session.db` (`whatsapp-rust` Signal/Noise state) and `archive.db` (encrypted local message archive)
  - `$XDG_RUNTIME_DIR/zapfast/`: `instance.lock` and `instance.sock`

---

## Architecture & Safety Design (`zapfast-cli`)

`zapfast-cli` matches ZapFast's core protocol stack (`whatsapp-rust` rev `719f294`, `rusqlite 0.43`, `clap 4.6`, `qrcode 0.14`, `mime_guess2 2.3`, `tokio 1`) while dropping GUI crates (`egui`, `winit`, `fastframe`, audio/PipeWire).

### Session Concurrency Guard
A single WhatsApp Web Multi-Device `session.db` holds Noise static keys and live Signal ratchets for one companion slot. Opening the same `session.db` concurrently from two processes corrupts ratchets and causes `StreamReplaced` disconnects.

Accordingly:
1. By default, `zapfast-cli` maintains its own isolated companion store at `~/.local/state/zapfast-cli/session.db` plus a lightweight SQLite index `~/.local/state/zapfast-cli/cli_cache.db` (populating contacts, groups, chats, and message summaries via `HistorySync`, `ContactUpdate`, live `Messages`, and `groups().list_participating()`).
2. Passing `--use-zapfast-session [ACCOUNT_ID]` targets `~/.local/state/zapfast/accounts/<ID>/session.db` for live commands ONLY when `pgrep -x zapfast` confirms desktop ZapFast is not running.

---

## CLI Reference

```text
zapfast-cli [GLOBAL OPTIONS] <COMMAND>
```

Global options:
- `--db <PATH>` (`ZAPFAST_CLI_DB`): custom `whatsapp-rust` `session.db` path
- `--cache <PATH>` (`ZAPFAST_CLI_CACHE`): custom local SQLite index path
- `--use-zapfast-session [ACCOUNT_ID]`: reuse ZapFast desktop account `session.db` (refused while desktop `zapfast` is running)
- `-v, --verbose`: enable `info`-level protocol logging

Commands:
- `link [--phone <E164>] [--code <8CHAR>] [--wait-sync <SECS>]` — Pair as a companion device using a Unicode terminal QR code or 8-char phone pairing code.
- `status [--json]` — Inspect local session identity, cache counts, and desktop ZapFast IPC/process status.
- `sync [--seconds <N>] [--quiet]` — Refresh participating groups, contacts, LID↔PN mappings, and drain offline/`HistorySync` events.
- `contacts [-q <SUBSTR>] [--json]` — List locally cached contacts and LID mappings.
- `groups [-q <SUBSTR>] [-r|--refresh] [--json]` — List groups from cache or refresh live from WhatsApp.
- `chats [-q <SUBSTR>] [-l <N>] [--json]` — List synced chats ordered by latest activity.
- `history <TARGET> [-l <N>] [--json]` — Print cached messages for a contact/group/JID.
- `send <TARGET> <MESSAGE...> [--json]` — Send a text message (`-` reads body from stdin) to a phone number, JID, `wa.me`/`whatsapp://` link, or unique cached name.
- `send-file <TARGET> <FILE> [-c <CAPTION>] [--as auto|doc|image|video|audio] [--name <NAME>] [--ptt] [--json]` — Encrypt, upload, and send a media or document attachment.
- `listen [--json] [--download-dir <DIR>]` — Stream live incoming messages (human-readable or JSONL), optionally downloading/decrypting attachments up to 100 MiB.
- `gui [TARGET]` / `gui-quit` / `gui-reload-themes` — Forward IPC commands to `/usr/bin/zapfast`.
