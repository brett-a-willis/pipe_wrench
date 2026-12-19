# pipe_wrench

**A fast, responsive desktop and CLI workbench for HL7® v2 (Health Level Seven® Version 2) interface troubleshooting and conversion projects.**

> **⚠️ DISCLAIMER — USE AT YOUR OWN RISK**
>
> **No Warranty & Production Safety:** `pipe_wrench` and `pipe_wrench_cli` are provided **"AS IS"**, without warranty or liability of any kind. Always validate parsed, scrubbed, or generated messages in a non-production test environment before sending them to any live EHR, interface engine, or clinical workflow—you are solely responsible for any downstream errors, outages, or data issues.
>
> **No Regulatory or Security Certification:** This local utility is **not** certified, audited, or attested for HIPAA, HITRUST, SOC 2, or any other compliance framework, and makes no compliance claims. You are solely responsible for ensuring your environment, PHI handling, and security controls meet your organization's requirements.

![pipe_wrench Dark Mode Screenshot](docs/screenshots/dark-mode.png)

---

## What It Does

| Capability | Highlights |
| --- | --- |
| **Inspection** | Syntax-highlighted wire view with active delimiters, escape sequences, and line endings alongside an interactive segment tree resolving HL7 field, component, and subcomponent names with bidirectional cursor sync. |
| **Editing** | Edit fields and components inline, populate empty fields without counting pipes, insert or reorder segments, and undo or redo changes with lossless preservation of unmodified messages. |
| **Message Comparison** | Compare messages side by side against a baseline with inline character diffs, segment occurrence alignment, and optional filtering of volatile fields like timestamps and control IDs. |
| **Filtering & Search** | Filter large logs with stacked boolean rules, wildcard repetitions, and comparison or regex operators, or search across files and directories with context columns and hit summaries. |
| **Transform & Scrub** | Run path-targeted find and replace with capture groups, normalize line terminators, translate delimiters, sort by timestamp, and deterministically scrub PHI into referentially consistent synthetic messages. |
| **Reporting & Extraction** | Build filtered CSV and JSON reports from selected fields, scan directories and archives for batch mismatches and message counts, and extract embedded Base64 or HL7 attachments. |
| **MLLP & TLS Networking** | Send and receive HL7 messages over MLLP with configurable ACKs, optional TLS and mTLS encryption, and automatic outgoing control-ID rewrites and timestamp refreshes. |
| **Archives & Portability** | Stream plain and compressed files or multi-entry archives directly, delivered as self-contained desktop and CLI executables with a responsive layout. |

---

## CLI (`pipe_wrench_cli`)

Shares the same parser, HL7 dictionary, filter syntax, and MLLP engine for scripted troubleshooting and conversion workflows:

```bash
# Scan directories/archives and summarize message types, apps, and batches
pipe_wrench_cli scan ./messages --ext txt,dat,hl7 --include-archives --group-by type,app,date --check-batches

# Filter messages with wildcard repetitions, contains (~=), regex (=~), and exists
pipe_wrench_cli filter ./inbound --filter "PID-3(*).1=123" --out matched_mrn.hl7
pipe_wrench_cli filter ./inbound --filter-field "PID-3(*).1 ~= 23" --filter-field "ROL-4 exists" --count

# Search with context columns and hit breakdowns
pipe_wrench_cli find ./inbound --field "PID-3(*).1=123" --with "MSH-10,MSH-9,PID-5.1" --summary

# Targeted field/component replace with regex capture groups
pipe_wrench_cli replace ./inbound.hl7 --find "OLD_(\\d+)" --replace "NEW_$1" --field PID-3.1.4 --regex --out updated.hl7

# Export filtered CSV/JSON reports
pipe_wrench_cli report ./batch.hl7 --fields "MSH-10:string,MSH-7:date,ROL-4.2:string,GT1-17.1:string" --filter "ROL-4 exists" --format csv --out report.csv

# Normalize line endings, strip MLLP framing, sort by MSH-7, or convert delimiters
pipe_wrench_cli convert ./batch.hl7 --out normalized.hl7 --term crlf --strip-envelope --sort-msh7

# Deterministically de-identify PHI into referentially-consistent synthetic messages
pipe_wrench_cli scrub ./prod_samples --out ./synthetic.hl7 --seed my-test-seed

# Extract Base64 / HL7 ED attachments (PDF, RTF, PNG, JPEG, etc.) from OBX-5 or custom fields
pipe_wrench_cli extract ./oru_batch.hl7 --out ./extracted_attachments

# Listen and send over MLLP (with optional --tls / mTLS)
pipe_wrench_cli listen --bind 127.0.0.1 --port 7772 --ack generated --ack-code AA --out received.hl7
pipe_wrench_cli send ./outbound.hl7 --host 127.0.0.1 --port 7772 --rewrite-control-id --refresh-timestamp
```

### PHI De-Identification (`scrub`)

> **Note:** Automated PHI scrubbing is best-effort only (custom Z-segments, unstructured notes, or embedded attachments may remain)—always inspect scrubbed output manually before sharing outside a secure environment.

---

## Installation

Download pre-built archives containing both `pipe_wrench` (GUI) and `pipe_wrench_cli` (CLI) for Windows (`x86_64`) and Linux (`x86_64`) from the [GitHub Releases](https://github.com/brett-a-willis/pipe_wrench/releases) page.

To build from source with a stable Rust toolchain:

```bash
cargo build --release --workspace
```

---

## License

Licensed under the [MIT License](LICENSE). This is a personal utility shared as-is without active issue tracking or support.

HL7® and Health Level Seven® are registered trademarks of Health Level Seven International. pipe_wrench is an independent utility and is not affiliated with, endorsed, or sponsored by Health Level Seven International.
