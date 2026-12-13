<!-- Modified by RenCrow Switch Core on 2026-09-22: added unofficial-fork identification and maintenance rules. -->
# RenCrow Switch Core

Unofficial fork of [OpenAI Codex](https://github.com/openai/codex) maintained for RenCrow. Not affiliated with or endorsed by OpenAI.

Purpose: improve compaction so obsolete instructions do not survive as active commands, while preserving current requirements and capabilities. **Compaction V2 is connected to the runtime when `rencrow_compaction = true`, including Normal, deterministic Emergency, candidate validation, checkpoint commit, and original-data retrieval. The Linux installation was updated from source `9a5e1e0c0` on 2026-10-05, including the malformed measurement telemetry discard policy. See the [current implementation and verified limits](COMPACTION_SPEC.md#compaction-current-state); runtime activation, individual thread success, and release acceptance are distinct checks.**

- [Fork改変ルール・上流更新・検証・復旧](FORK_RULES.md)
- [Compaction specification: upper spec, implementation spec (scope freeze), status and records](COMPACTION_SPEC.md)
- [共通ハーネス実装仕様 v1.0 — Switch先行・既存コード対応・受入行列（設計、実装未着手）](COMMON_HARNESS_IMPLEMENTATION_SPEC.md)
- [Separate compaction candidate CLI](COMPACTION_CLI.md)
- `rencrow-compaction-diagnose --rollout <session.jsonl> [--logs-db <CODEX_HOME/logs_2.sqlite>]` はRenCrow Compaction V2のcheckpoint・Normal/Emergency回数・同threadのV2警告を読み取り専用で集計する。通常Codexの圧縮は数えない。会話本文と警告原文は出力しない。`--logs-db`未指定時はrolloutの`CODEX_HOME`から推定し、DBがなければ`log_status=unavailable`とする。
- Emergency時の失敗理由と完了済みresponse payloadを確認する場合、session開始時に
  `CODEX_ROLLOUT_TRACE_ROOT`を設定した上でtrace bundleを渡す。traceはopt-inのsession-wide・
  best-effort記録で、prompt、response、tool dataを含み得る。CLIはEmergency直前の同thread
  `token_usage_record`のresponse IDをtraceの`InferenceCompleted`とthread・IDで照合し、bundle内
  payloadのpath、size、SHA-256だけを報告する。この照合はfailure causalityを証明しない。traceに
  保存されるのは正規化済みresponse payloadで、wire上のSSE bytesは保持しない。

```sh
rencrow-compaction-diagnose --rollout <session.jsonl> \
  --trace-bundle <trace-bundle> --warning-output <new-private-file>
```

`--warning-output`は新規fileに限り、Unixではmode `0600`でV2 same-thread warning本文を保存する。
fileは8-byte big-endian lengthとそのbyte数のwarning本文を時系列順に繰り返す。JSON/stdoutには
本文を出さない。trace bundle自体がresponse payloadの原本であり、CLIはresponseを複製しない。
- [Local build and Codex-switch integration](FORK_BUILD.md)
- [Contributor instructions](AGENTS.md)
- [License](LICENSE) / [Attribution notices](NOTICE)

A Linux `fork-deploy` build is installed locally as `rencrow-switch-core` for Codex-switch. Binary hash equality and Compaction V2 activation were verified in tmux `ren1` on 2026-10-05. A native macOS ARM64 deployment on host 207 was verified on 2026-10-25: real tool execution, two Normal V2 compactions, instruction replacement, and same-thread resume. See the bounded [host 207 acceptance record](FORK_BUILD.md#macos-host-207). No public fork binary release or Windows runtime acceptance is claimed. The original README below describes **official OpenAI Codex**, including its installers, services and support links; those commands do not install this fork.

---

<p align="center"><strong>Codex CLI</strong> is a coding agent from OpenAI that runs locally on your computer.
<p align="center">
  <img src="https://github.com/openai/codex/blob/main/.github/codex-cli-splash.png" alt="Codex CLI splash" width="80%" />
</p>
</br>
If you want Codex in your code editor (VS Code, Cursor, Windsurf), <a href="https://developers.openai.com/codex/ide">install in your IDE.</a>
</br>If you want the desktop app experience, run <code>codex app</code> or visit <a href="https://chatgpt.com/codex?app-landing-page=true">the Codex App page</a>.
</br>If you are looking for the <em>cloud-based agent</em> from OpenAI, <strong>Codex Web</strong>, go to <a href="https://chatgpt.com/codex">chatgpt.com/codex</a>.</p>

---

## Quickstart

### Installing and running Codex CLI

Run the following on Mac or Linux to install Codex CLI:

```shell
curl -fsSL https://chatgpt.com/codex/install.sh | sh
```

Run the following on Windows to install Codex CLI:

```shell
powershell -ExecutionPolicy ByPass -c "irm https://chatgpt.com/codex/install.ps1 | iex"
```

The standalone installers download from `https://releases.openai.com/codex` by default and fall back to GitHub Releases if a metadata or asset download is unavailable. To force GitHub Releases, set `CODEX_INSTALLER_USE_RELEASES_OPENAI_COM` to `false` (`0` and `no` are also accepted):

```shell
curl -fsSL https://chatgpt.com/codex/install.sh | CODEX_INSTALLER_USE_RELEASES_OPENAI_COM=false sh
```

```powershell
$env:CODEX_INSTALLER_USE_RELEASES_OPENAI_COM='false'; irm https://chatgpt.com/codex/install.ps1 | iex
```

Codex CLI can also be installed via the following package managers:

```shell
# Install using npm
npm install -g @openai/codex
```

```shell
# Install using Homebrew
brew install --cask codex
```

Then simply run `codex` to get started.

<details>
<summary>You can also go to the <a href="https://github.com/openai/codex/releases/latest">latest GitHub Release</a> and download the appropriate binary for your platform.</summary>

Each GitHub Release contains many executables, but in practice, you likely want one of these:

- macOS
  - Apple Silicon/arm64: `codex-aarch64-apple-darwin.tar.gz`
  - x86_64 (older Mac hardware): `codex-x86_64-apple-darwin.tar.gz`
- Linux
  - x86_64: `codex-x86_64-unknown-linux-musl.tar.gz`
  - arm64: `codex-aarch64-unknown-linux-musl.tar.gz`

Each archive contains a single entry with the platform baked into the name (e.g., `codex-x86_64-unknown-linux-musl`), so you likely want to rename it to `codex` after extracting it.

</details>

### Using Codex with your ChatGPT plan

Run `codex` and select **Sign in with ChatGPT**. We recommend signing into your ChatGPT account to use Codex as part of your Plus, Pro, Business, Edu, or Enterprise plan. [Learn more about what's included in your ChatGPT plan](https://help.openai.com/en/articles/11369540-codex-in-chatgpt).

You can also use Codex with an API key, but this requires [additional setup](https://developers.openai.com/codex/auth#sign-in-with-an-api-key).

## Docs

- [**Codex Documentation**](https://developers.openai.com/codex)
- [**Contributing**](./docs/contributing.md)
- [**Installing & building**](./docs/install.md)
- [**Open source fund**](./docs/open-source-fund.md)

This repository is licensed under the [Apache-2.0 License](LICENSE).
