# Switch 設定の正本（rencrow/codex）

RenCrow版Codex（Switch）の設定の正本はこの目录に置く。206 と 207 は同じ設定を使う。Switch単体で使う場合とRenCrowから使う場合で設定は変えない。Workspace には置かない。

置き場所の理由: [FORK_RULES.md](../../FORK_RULES.md) の「fork固有文書はrootに置き、上流の `docs/` を一般製品文書の置き場へ変更しない」に従い、fork固有の設定資産を root 直下の `rencrow/` に置いた。上流 `docs/` は使わない。

## ここに置くもの（正本）

| ファイル | 内容 |
| --- | --- |
| `rencrow.config.toml` | Switch の設定ひな形。マシン固有値は placeholder |
| `roles/*.toml` | 役割ごとの許可tool・sandbox・モデル（7件） |
| `subagent-selection.json` | 役割→モデルの対応表（どの役割がどのモデルかの一覧） |

## RenCrow_LLM 側に残すもの（ここには置かない）

- Gateway・モデル一覧（`rencrow-model-catalog.json` の生成元）
- placeholder 解決処理（`codex_profile.go` の catalog placeholder、`codex_profile_local.go` の `resolveCodexMCPPlaceholders`）
- advisor MCP（`rencrow_advisor.py`）と executor policy file
- 起動の入口 `codex-switch`（launcher）と `install.sh`

RenCrow_LLM 側は「ひな形を読み、placeholder を解決して各マシンへ書き出す」担当。Switch_Core はひな形の内容の正本。

## placeholder 一覧

| placeholder | 意味 | 解決する側 |
| --- | --- | --- |
| `/absolute/path/to/rencrow-model-catalog.json` | そのマシンのモデル一覧ファイルの絶対 path（`$CODEX_HOME` 配下）。ひな形にちょうど1回必要 | RenCrow_LLM（既存） |
| `/absolute/path/to/.rencrow/mcp/rencrow_advisor.py` | advisor MCP サーバのスクリプト絶対 path | RenCrow_LLM（既存） |
| `/absolute/path/to/.rencrow/mcp/rencrow_delegate.py` | delegate MCP（現行は無効。source から削除済みなので配備側で無効のまま） | RenCrow_LLM（既存） |

executor 固定 policy（`executor-model-policy.json`、KAT・Bonsai の2つの実作業担当）はひな形に書かない。ホストごとの実ファイルとして、生成先の profile と同じ `$CODEX_HOME` に置く。置いてあれば RenCrow_LLM の `rencrow-llm codex-profile render` が、有効な `rencrow_advisor` に `[mcp_servers.rencrow_advisor.env]` の `RENCROW_ADVISOR_EXECUTOR_POLICY_FILE` を自動で足す（RenCrow_LLM e7fa06b）。置いていなければ advisor は従来どおりの動作。policy の書式と検査は RenCrow_LLM `examples/codex/mcp/EXECUTOR_POLICY.md` が正本。

`[projects.*]` の trust 設定と `[tui]` はマシン個別なのでひな形に書かない。RenCrow_LLM 側の `preserveCodexLocalState` が既存値を保持する。

## 役割→モデル対応（2026-12-15 オーナー決定）

オーナー決定「Laguna は存在しません。Bonsai に入れ替えて。Bonsai と KAT はエグゼキュータとして全ての作業を負える」を反映（この決定記録以外の箇面に model 名として Laguna は使いません）。KAT・Bonsai の route 名と alive は 206 の catalog と Gateway 一覧（read-only）で確認済み。

| 役割 | model | 種別 | 権限 |
| --- | --- | --- | --- |
| （主＝オーケストレータ） | `qwen38-flash--rtx5060` | 主 | allowlist 25、書き込み可 |
| default | `kat-coder25-35b-a3b-philadelphia--rx6800x2` | エグゼキュータ | 実装（apply_patch 可） |
| worker | `kat-coder25-35b-a3b-philadelphia--rx6800x2` | エグゼキュータ | 実装（apply_patch 可） |
| worker_bonsai | `ternary-bonsai-2-5-27b-q2-0--rx6800-vulkan3` | エグゼキュータ | 実装（worker と同じ） |
| explorer | `ternary-bonsai-2-5-27b-q2-0--rx6800-vulkan3` | エグゼキュータ | 読み取り専用 |
| verifier | `ternary-bonsai-2-5-27b-q2-0--rx6800-vulkan3` | エグゼキュータ | 検証（require_check） |
| analyst | `ternary-bonsai-2-5-27b-q2-0--rx6800-vulkan3` | エグゼキュータ | 読み取り専用 |
| advisor | `gpt-6.1-sol`（provider `openai`） | アドバイザー | 読み取り専用 |

role file は必ず `model = ...` の行で始める（RenCrow_LLM の launcher はこの形でだけ route を解決する）。`subagent-selection.json` には Gateway の local route を使う role だけを入れる。advisor のような cloud role（`model_provider = "openai"`）は表に入れない。表に入れると launcher が「Gateway に無い route」として role を無効にするため。fork-ci の `check_codex_config.py` がこの2点を検査する。

explorer/verifier/analyst は 207 実設定では `enabled = false` だったが、正本では有効（`enabled = false` を外した）。権限制限（read_only・allowlist・guard）はそのまま。

オーナー決定（2026-12-15）で `worker_qwen` は削除し `worker` に統合した。role file・上の対応表・ひな形の `[agents.*]` から削除済み（実配置へは次の段階で反映する）。

## 206・207 への配布手順（案・未実施）

[FORK_BUILD.md](../../FORK_BUILD.md) の配置手順と同じ流れにする。

1. 対象マシンの既存設定（`rencrow.config.toml`、`roles/`）をバックアップ（既存ファイルは削除せず残す）
2. 正本のひな形をコピーし、RenCrow_LLM 側の解決処理で placeholder を解いて書き出す（`$CODEX_HOME` は 206 が `~/.codex`、207 が `~/.codex-switch`）
3. 再起動（稼働中の session を黙って止めない。停止対象と順序を先に決める）
4. 確認: 起動後の role 解決結果・許可tool・読み取り専用制限・advisor MCP が動いていること

## 認証情報

認証情報（auth.json、鍵、token）はこの目录に置かない。既存の認証は参照のみ。
