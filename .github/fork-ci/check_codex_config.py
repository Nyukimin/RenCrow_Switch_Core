#!/usr/bin/env python3
"""Switch所有の変更設定資産（rencrow/codex/）の構文・対応検査。

fork-ci专用。上流Codexの設定・検査は対象にしない（FORK_RULES「基本セット以外の変更別テスト」）。
tomllib / json で構文を確認し、role file と subagent-selection.json の1:1対応と
model / provider の一致を照合する。判定できない追加ファイルは fail closed。
"""

import json
import sys
import tomllib
from pathlib import Path

CANONICAL_DIR = Path(__file__).resolve().parents[2] / "rencrow" / "codex"
SELECTION = "subagent-selection.json"
ROLES_DIR = "roles"
CONFIG = "rencrow.config.toml"

# selection 表の provider が示す provider 名と、その provider で許す model 接頭辞。
PROVIDER_MODEL_PREFIX = {"openai": "gpt-"}
# provider 表記がない role（ローカル route）が固定してよい provider 名。
LOCAL_PROVIDER = "rencrow"


def main() -> int:
    failures: list[str] = []

    if not CANONICAL_DIR.is_dir():
        print(f"FAIL: canonical dir missing: {CANONICAL_DIR}")
        return 1

    # 1) 全ファイルの構文（拡張子で判定、不明は fail closed）
    toml_files: dict[Path, dict] = {}
    json_files: dict[Path, dict] = {}
    for path in sorted(CANONICAL_DIR.rglob("*")):
        if path.is_dir():
            continue
        if path.suffix == ".toml":
            try:
                toml_files[path] = tomllib.loads(path.read_text(encoding="utf-8"))
            except Exception as exc:  # noqa: BLE001
                failures.append(f"{path.relative_to(CANONICAL_DIR)}: TOML parse error: {exc}")
        elif path.suffix == ".json":
            try:
                data = json.loads(path.read_text(encoding="utf-8"))
            except Exception as exc:  # noqa: BLE001
                failures.append(f"{path.relative_to(CANONICAL_DIR)}: JSON parse error: {exc}")
                continue
            if not isinstance(data, dict):
                failures.append(f"{path.relative_to(CANONICAL_DIR)}: top-level JSON is not an object")
                continue
            json_files[path] = data
        elif path.suffix == ".md":
            continue
        else:
            failures.append(f"{path.relative_to(CANONICAL_DIR)}: unclassified file type, needs a rule")

    # 2) role file <-> selection 表の1:1対応
    roles_dir = CANONICAL_DIR / ROLES_DIR
    role_files = {p.stem: p for p in sorted(roles_dir.glob("*.toml")) if p in toml_files}
    sel_path = CANONICAL_DIR / SELECTION
    sel = json_files.get(sel_path)
    if sel is None:
        failures.append(f"{SELECTION}: missing or unparsed")
        sel_roles: dict = {}
    else:
        sel_roles = sel.get("roles") or {}
        if not isinstance(sel_roles, dict):
            failures.append(f"{SELECTION}: roles is not an object")
            sel_roles = {}

    # model 行は先頭（launcher がこの形でだけ route を解決する）。
    for name, path in role_files.items():
        if not path.read_text(encoding="utf-8").startswith("model = "):
            failures.append(f"{ROLES_DIR}/{name}.toml must start with its model line")
    # cloud role（model_provider が rencrow 以外）は local route 表に入れない。
    # launcher は表にある role の route が Gateway に無いと role を無効にするため。
    cloud_roles = {
        name for name, path in role_files.items()
        if toml_files[path].get("model_provider") not in (None, LOCAL_PROVIDER)
    }
    for name in sorted(cloud_roles):
        provider = toml_files[role_files[name]].get("model_provider")
        prefix = PROVIDER_MODEL_PREFIX.get(provider)
        model = toml_files[role_files[name]].get("model") or ""
        if prefix is None or not model.startswith(prefix):
            failures.append(f"cloud role {name}: provider {provider!r} with model {model!r} is not allowed")
        if name in sel_roles:
            failures.append(f"cloud role {name} must stay outside {SELECTION}")
    for name in sorted(set(role_files) - set(sel_roles) - cloud_roles):
        failures.append(f"role file {ROLES_DIR}/{name}.toml has no entry in {SELECTION}")
    for name in sorted(set(sel_roles) - set(role_files)):
        failures.append(f"{SELECTION} role {name} has no {ROLES_DIR}/{name}.toml")

    # 3) model / provider の一致
    for name in sorted(set(role_files) & set(sel_roles)):
        role = toml_files[role_files[name]]
        entry = sel_roles[name]
        if not isinstance(entry, dict):
            failures.append(f"{SELECTION}: role {name} entry is not an object")
            continue
        route = entry.get("model_route")
        role_model = role.get("model")
        if not route or not role_model:
            failures.append(f"role {name}: model or model_route missing")
            continue
        if role_model != route:
            failures.append(f"role {name}: role file model {role_model!r} != selection model_route {route!r}")
        provider = entry.get("provider")
        role_provider = role.get("model_provider")
        if provider is None:
            if role_provider is not None and role_provider != LOCAL_PROVIDER:
                failures.append(
                    f"role {name}: selection has no provider (local route) but role file pins {role_provider!r}"
                )
        else:
            prefix = PROVIDER_MODEL_PREFIX.get(provider)
            if prefix is None:
                failures.append(f"role {name}: unknown provider {provider!r} in {SELECTION}")
            elif not role_model.startswith(prefix):
                failures.append(f"role {name}: provider {provider} expects model prefix {prefix!r}, got {role_model!r}")
            if role_provider != provider:
                failures.append(f"role {name}: role file model_provider {role_provider!r} != selection provider {provider!r}")

    # 4) ひな形の必須 placeholder と allowlist の存在
    cfg_path = CANONICAL_DIR / CONFIG
    cfg = toml_files.get(cfg_path)
    if cfg is None:
        failures.append(f"{CONFIG}: missing or unparsed")
    else:
        if "rencrow_tool_allowlist" not in cfg:
            failures.append(f"{CONFIG}: rencrow_tool_allowlist missing")
        if "model_catalog_json" not in cfg:
            failures.append(f"{CONFIG}: model_catalog_json placeholder missing")
        agents = (cfg.get("agents") or {})
        if not isinstance(agents, dict):
            failures.append(f"{CONFIG}: agents is not a table")
            agents = {}
        for name in sorted(set(agents) - {"max_threads", "max_depth"}):
            if name not in role_files:
                failures.append(f"{CONFIG}: [agents.{name}] has no {ROLES_DIR}/{name}.toml")
        for name in sorted(set(role_files) - set(agents)):
            failures.append(f"{ROLES_DIR}/{name}.toml is not referenced from [agents.*] in {CONFIG}")

    for f in failures:
        print(f"FAIL: {f}")
    if failures:
        return 1
    print(
        f"OK: {len(toml_files)} TOML + {len(json_files)} JSON checked under {CANONICAL_DIR.name}/; "
        f"{len(sel_roles)} roles 1:1 with {SELECTION}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
