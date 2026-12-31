# Lizi ToB Harness

[简体中文](README.md) · [Phase 1 evaluation](docs/learning-phase1.md) · [MIT](LICENSE)

**Teach Lizi a recurring spreadsheet task by showing it two completed batches. Review its first attempt before handing over the next batch.**

The Windows desktop MVP turns multiple CSV or TSV inputs into a single report. For example, match supply requests to a price list by item ID, then calculate the amount for each request. The interface currently uses Chinese labels.

## Try it on Windows

Extract the entire portable package to a writable folder and run `start-lizi.bat`. A source checkout requires a [build](#build-and-verify) first.

1. **Prepare examples.** Use the sample folder in the portable package or run the command below from the repository root with a new or empty destination.
2. **Discover.** Open **工作接手 → 选择文件夹**, choose **试用文件夹**, grant access and click **开启观察**. Use a writable project. Lizi looks for matching inputs and reports across two completed batches, plus a new batch. It uses table structure, shared values and file modification times. Duplicate copies do not count as additional history.
3. **Learn and preview.** [Connect a model](#connect-a-model), click **查看试做** and review the data-sharing prompt. The model writes JavaScript to validate inputs, transform tables and verify the result. Lizi replays the historical examples in isolation and compares cells before previewing the new batch. Check the sample amounts for R301 and R302 against 48 and 91.
4. **Approve.** Click **确认接手** to write a new CSV under **栗子成品**. Copy the two files from each numbered folder under **后续批次** into the watched folder, one batch at a time. Wait for each delivery before continuing. Ordinary reuse checks the input contract and runs the approved skill without another model call.
5. **Handle changes.** Batch 02 switches to TSV and reorders columns. A contract mismatch or explicit script rejection blocks normal delivery. Lizi may ask the model to repair the program, replay approved examples and present a new preview for approval. Ambiguous inputs or failed repairs may need manual intervention. After batch 03, click **暂停接手** and add batch 04 to check that no new file appears.

```powershell
node scripts/verify-pilot.cjs --sample "$HOME\LiziPilotDemo"
```

**Approval is session-scoped.** Closing the panel keeps observation active. Pausing, changing projects, refreshing or exiting requires renewed authorization and learning. The page polls about every five seconds. Authorization expires after 90 seconds without renewal. Previously delivered files remain in place.

## Connect a model

Use **连接一个模型** on the home screen, **设置 → 模型管理** at bottom left, or **离线体验 → 管理模型** in the composer. Discovery runs locally. Learning and repair require a real API with strong JavaScript generation capabilities. Use an organization-approved cloud model for the pilot.

| Group | Options |
| --- | --- |
| China | DeepSeek, Alibaba Cloud Bailian, Volcano Engine (Doubao / Ark), SiliconFlow, Moonshot AI (Kimi), Zhipu AI (GLM) |
| International | OpenAI, Claude, Gemini, OpenRouter |
| Custom / local | OpenAI-compatible endpoint, existing Ollama service |

Enter the provider key and test the connection. Ark accepts a model or inference endpoint ID. For a proxy, New API server or enterprise gateway, choose **自定义兼容接口**, supply the Base URL (for example, `https://gateway.example.com/v1`) and key, then fetch the model list or type a model ID. Provider availability and model quality vary. No weights or credentials are bundled.

## Scope and data handling

- Only first-level UTF-8 CSV and TSV files are observed. Export Excel workbooks first. Use a dedicated folder with up to 512 entries, 64 tables, 1 MiB per file and 8 MiB total.
- Folder discovery reads table contents locally. It does not record desktop input or screen activity. **Approving a trial allows relevant samples to be sent to the selected provider, including data needed for later repair.** File aliases do not redact cell values. Use authorized, de-identified data. Keep credentials, workspace state, conversations, business files and run artifacts out of Git.
- Generated scripts run inside a Windows LPAC sandbox with embedded QuickJS, without network access, runtime package installation or unrestricted file access. Isolation does not guarantee business correctness. Independently review high-impact results.

## Build and verify

Use Windows x64, PowerShell 7, stable Rust/Cargo with a matching native C/C++ toolchain, Python 3.12 and Node.js 22. Use an ASCII checkout path and exit any running copy before updating. From the repository root, build both the desktop app and the learning worker.

```powershell
$env:CARGO_TARGET_DIR = Join-Path $PWD 'target'
cargo fetch --locked
.\scripts\build-release.ps1 -SkipPackage
.\scripts\build-learning.ps1
.\start-lizi.bat
```

The [desktop script](scripts/build-release.ps1) runs checks and installs the binaries. The [learning script](scripts/build-learning.ps1) builds offline from the fetched dependencies. Keep `dist/learning/lizi-learn-worker.exe` in place.

Run these focused checks without an API key.

```powershell
cargo test --locked -p lizi-learning --lib discovery::tests
cargo test --locked -p lizi-store --lib hydrate_defaults_
cargo test --locked -p lizi-llm --lib mock_chat_explains_offline_mode_and_model_management
python -I -B -X utf8 scripts/verify-distribution.py binaries --bin-dir dist
```

Discovery was checked against four recurring workflows and three distractor cases. Desktop checks covered clean startup, provider groups, custom fields and offline navigation. In the [earlier CLI evaluation](docs/learning-phase1.md), a real model handled five synthetic blind cases. Two passed directly, two needed repair and one needed human clarification. These results do not establish customer accuracy. The full desktop workflow with a production cloud API, including automatic reuse and repair, still needs end-to-end validation.

## Architecture

- [UI](crates/lizi-web/assets/js/pilot.js) and [service](crates/lizi-web/src/routes/pilot.rs) manage consent, model binding, previews and delivery.
- [Discovery](crates/lizi-learning/src/discovery.rs) and [learning](crates/lizi-learning/src/flow/online.rs) handle file pairing, contracts, replay and repair.
- [Model transport](crates/lizi-learning/src/model/transport.rs) and [runtime](crates/lizi-runtime) use the selected API for desktop learning without a local Codex CLI dependency.
- [Sandbox](crates/lizi-sandbox) and [QuickJS worker](crates/lizi-learning/src/bin/lizi-learn-worker.rs) isolate execution and enforce resource limits.

## License

[MIT License](LICENSE). Retain the copyright and permission notice when redistributing.
