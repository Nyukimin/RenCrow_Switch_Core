---
name: rencrow-security-review
description: Review RenCrow Switch Core source for security-boundary regressions on explicit request or when Fork Rules require it during final PR, diff, or release review.
---

# RenCrow Security Review

Follow the [Fork Rules](../../../FORK_RULES.md#セキュリティレビュー) for timing and scope. This workflow takes its source-review and independent-verification approach from [Cloudflare's security-audit-skill](https://github.com/cloudflare/security-audit-skill).

## Scope and method

- Use read-only Git commands to identify the repository, base, target revision, changed paths, and evidence IDs. Use `git diff --no-ext-diff --no-textconv` for patches and use locally available refs.
- For dirty review evidence, include relevant untracked source paths in scope and in the dirty-diff digest because `git diff` omits them. If the user explicitly supplies a scoped source snapshot, review only those paths and set `scope.base` to `not_applicable`.
- **CLI:** determine scope and evidence IDs, and validate JSON if requested. **LLM:** interpret source semantics and trace existing routes from input through role and policy checks to the final operation. Check that controls remain effective and that no route bypasses them. **Boundary:** keep the review read-only, obey existing role and tool allowlists, and send no repository data outside the authorized review context.
- Report only source-supported candidates. Include the affected actor or resource, missing control, concrete impact, exact path and line, narrow corrective suggestion, and verification verdict. Do not edit code or execute target code.
- An already-authorized read-only independent reader must check the requested scope and each candidate's raw source and impact before any finding is `confirmed`. Do not widen permissions to obtain a reader. If scope or evidence is unavailable, the reader is unavailable, or a material point is unresolved, mark it `unverified` and set overall `status` to `partial`. Do not claim a clean or no-findings result unless an independent reader checked the full scope.

## Safety and response

Do not create payloads or proof-of-concept exploits, reproduce exploitation, probe runtime or deployed systems, read credentials, use an external agent runner, fetch dependencies, or send data over a network. Do not save, publish, comment, label, or otherwise mutate repository or review state. Do not wait for a human or expand the requested scope. This review does not replace existing tests or release checks.

For a dedicated review, return a machine-readable JSON object in the response by default. Use the following keys and use `null` for inapplicable revision values.

- `scope` with `base` and `paths`, and `revision` with `target_commit`, `dirty_diff_digest`, and `source_snapshot_digest`.
- `evidence` entries with `id`, `path`, and `line`.
- `findings` entries with `path`, `line`, `actor_or_resource`, `missing_control`, `impact`, `fix`, and `verdict` (`confirmed`, `rejected`, or `unverified`).
- `status` set to `complete` only when the full requested scope is available and independent checks are finished. Otherwise use `partial` and list the reason in `limits`.

When routed from the general code-review skill, return this object to that orchestrator, which keeps its Markdown and label behavior.
