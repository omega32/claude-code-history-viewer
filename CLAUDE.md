# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

**Hermes native provider:** `src-tauri/src/providers/hermes.rs` owns read-only `state.db` discovery and display-history normalization, independently of the inference backend. Use the existing normalized provider/listing/dump pipeline; do not invoke Hermes's database initializer or inherit another provider's lifecycle writers, snapshot cursor or stable-record certification. The owning specification and source evidence are in `specs/2026-10-05-hermes-provider/`.

**Hermes backup protocol:** `specs/2026-10-05-hermes-backup/` owns the strict source inventory and isolated standalone-database contract advertised as `hermes-backup-v1`. ccmsg captures and publishes the databases; the base lists and dumps only the supplied payload, never current Hermes roots or external attachments. PowerPoint backup support remains deferred.

If the user's prompt starts with “EP:”, then the user wants to enhance the prompt. Read the PROMPT_ENHANCER.md file and follow the guidelines to enhance the user's prompt. Show the user the enhancement and get their permission to run it before taking action on the enhanced prompt.

The enhanced prompts will follow the language of the original prompt (e.g., Korean prompt input will output Korean prompt enhancements, English prompt input will output English prompt enhancements, etc.)

## Principal

**Offline backup carrier coverage:** `claude-backup-carrier-coverage-v1` adds a Claude-only `--include-coverage` flag to `--list-backup-sessions`. Its schema-v1 JSON envelope carries ordinary sessions and payload-relative omitted carriers with reasons. Only positive native evidence certifies a nested sidechain-only carrier or a top-level local-command-only carrier. Other omissions remain unresolved. The default command still emits the session array. Offline Copilot covers both current and legacy empty-window carriers, including flat JSON, and ccmsg certifies zero-request exclusions with its verified-backup decoder. See the [ccmsg backup roadmap](../../My%20Tools/My%20Commit%20Message%20Generator/docs/workflows/session-backup-roadmap.md#persistent-backup-session-indexes-implemented).

Use pnpm Package Manager.

`gemini`/`codex` CLIs are **opt-in adversarial reviewers only** — invoke them
solely with explicit user approval (see `.claude/commands/pr-review-check.md`),
never as a mandatory first step.

가독성이 높은 설계 추구
예측 가능성이 높은 설계 추구
높은 응집도 설계 추구
낮은 결합도 설계 추구

## Project Overview

Claude Code History Viewer is a Tauri-based desktop application that allows users to browse and analyze conversation history from multiple AI coding assistants: Claude Code (`~/.claude`), Codex CLI (`~/.codex`), OpenCode (`~/.local/share/opencode/`), GitHub Copilot CLI (`~/.copilot/session-state/`), and VS Code Copilot Chat (`<UserData>/workspaceStorage/<hash>/chatSessions/` plus projectless chats in `<UserData>/globalStorage/emptyWindowChatSessions/`).

### Headless interruption normalization

The headless dump contract stamps provider-generated terminal cancellation as `subtype:"interruption"`. Claude classification is deliberately limited to an exact whole user-role payload of `[Request interrupted by user]` or `[Request interrupted by user for tool use]` (scalar text or one text block); it adds `data.reason:"interrupted"`, excludes the record from conversational counts/title fallbacks while retaining it as session activity, and uses metadata cache version 17. Embedded, extended, or multi-block quotations do not qualify, but Claude records no independent provenance capable of distinguishing an authored message whose complete content equals one sentinel. Codex converts authoritative `event_msg.turn_aborted` to the same subtype and `[interrupted]` content while retaining `data.providerTurnId`, reason, and available timing; the abort terminalizes that exact task lane, and snapshot cursor version 10 prevents older prefixes from omitting the event. Do not infer interruption from arbitrary quoted prose or Codex's raw `<turn_aborted>` model-context carrier.

### Codex final-response evidence

The headless `codex-final-response-v1` feature carries an optional `data.finalAgentMessageSha256` on the normalized `waiting_for_task` completion when both the selected Codex session and the source carrier belong to main sessions. This excludes spawned-agent records inherited across a fork. The original `task_complete` must identify its turn, have an absent or null error and contain a nonblank string in `last_agent_message`. The value is `sha256:` plus the lowercase UTF-8 SHA-256 of the complete string after removing NULs and trimming ECMAScript whitespace at both ends. Interior line endings are significant. Missing evidence leaves an ordinary completion. Non-null errors use status `failed`, with `retrying` for `error.codex_error_info == "server_overloaded"`. A capacity retry keeps its active turn open for subsequent records and checkpoints. This advances the native prompt semantic revision to `2` because it also preserves prompt attribution across a retry. Consumers compare the digest with the recorded assistant text for that turn before marking its displayed passage.

### Claude prompt correlation

`specs/2026-10-29-claude-prompt-identity/` owns the additive `claude-prompt-id-v1` feature and `data.providerPromptId` proof. Require the native top-level canonical `promptId`, positive `promptSource:"user"|"sdk"`, an ordinary certified message record and non-sidechain provenance; the native message `uuid` remains a distinct identity. Strip reserved raw-data lookalikes and preserve unsupported text/opaque metadata. Claude cursor version 3 refreshes older normalized prefixes; metadata cache facts remain unchanged. This is content correlation, not lifecycle or control authority.

Claude browser context adds optional `data.claudeBrowserInstruction:true` for the first text block of an ordinary certified main-session user record with `promptSource:"user"|"sdk"`. Require a single standalone, nonempty `<browser_instruction>` wrapper, another nonblank text block in the same record, and one unambiguous native `textAuthors` app span from zero to the first block's complete UTF-8 byte length. Remove raw copies of the reserved marker. Preserve the original content blocks and omit proof on ambiguity. Claude cursor version 4 and native prompt semantics epoch 3 refresh older projections without changing the listing metadata cache. The [ccmsg cleanup contract](../../My%20Tools/My%20Commit%20Message%20Generator/README.md#ide-tag-handling) owns rendering and the legacy exact-text fallback.

### Prompt candidate transport

By default, the additive `prompt-candidates-v1` feature and `--dump-session-prompt-candidates` command return exact normalized Codex/Claude initiating candidates for one to eight explicit task UUIDs after complete ordinary loading and all-record reference collision checks. Preserve unreferenced/duplicate candidates and sidechain metadata; cleanup and final selection remain consumer-owned. Strict options, validator parity, create-new output and performance scope are owned by `specs/2026-10-30-prompt-candidate-transport/`. Ordinary dumps and provider replay remain unchanged.

On Windows, `codex-prompt-state-cache-v1` advertises the optional bare `--prompt-state-cache` flag for Codex candidate reads across one-shot processes. The bounded complete engine state is current-user DPAPI protected with inner integrity, current executable/package/epoch/profile/path binding and fresh native prefix/lineage proof before reuse. Cache and maintenance failures preserve the ordinary full result; default reads and normalized arrays stay compatible. `CCHV_PROMPT_STATE_CACHE_DIR` is an absolute dedicated cache-only override, separate from `CODEX_HOME`; unsupported platforms use the full path without persistence. This is at-rest protection, not executable attestation against malicious same-user processes. The owning contract, limits, isolated tests and whole-command acceptance live in `specs/2026-10-30-codex-prompt-state-cache/`.

### Prompt semantic revision

`prompt-semantics-revision-v1` adds the explicit positive-decimal `prompt_semantics_revision` string to `--capabilities`. Maintain its shared Codex/Claude epoch in `src-tauri/src/prompt_candidates.rs`, independently of application releases, source/executable identities and retained-state versions. Advance it for result-affecting native prompt normalization, binding, certification, all-record collisions, candidate selection or source visibility/refusal changes; retain it for unrelated releases and proven semantic parity. This is a maintainer declaration, not automatic change detection or attestation, and does not replace required cursor/cache compatibility bumps. The exact contract and consumer legacy-null/advertised-invalid behavior are owned by `specs/2026-11-02-prompt-semantics-revision/`.

### Codex image artifact normalization

The headless `image-artifacts-v1` capability preserves presentation and tool-result image proofs without treating arbitrary tool images as chat output. Final-Markdown images retain the existing exact provider-turn, tool-result byte identity, and local-path correlation chain. Narrowly parsed `Promise.all` exec shapes additionally map each literal `tools.view_image` call to its output when either named destructured bindings are emitted individually through `image(variable.image_url)` or one result-array binding is emitted in order through an exact `for (const item of results) image(item.image_url)` loop; unmatched counts, duplicate variables, nonliteral paths, reordered or transformed collections, blocks, trailing code, and all unrecognized JavaScript are rejected. Completed `event_msg.image_generation_end` records are normalized separately as `provider_rendered_image` Canvas artifacts whose base64 source, call ID, media identity, and presentation kind remain in one message. Because those events currently carry no turn ID, they are emitted only while exactly one non-ambiguous task owns the event; overlap omits them. Generic `tool_result_image` descriptors gain optional `producer:{kind:"mcp",server,tool}` metadata from either one direct `mcp__*` function namespace or one uniquely correlated completed `McpToolCall` image in the same provider turn; exact call identity wins over byte correlation, while conflicting call evidence or the same bytes from distinct producers omits the producer instead of guessing. Nested `exec` and deferred `wait` delivery therefore retain the actual inner MCP producer rather than the outer envelope. Authored Codex prompt images retain source semantics independently: URL/data carriers normalize as `source.type:"url"`, while legacy `local_images[]` and paginated `local_image.path` carriers normalize as `source.type:"path"` so Windows and POSIX paths are never presented as URL schemes. Snapshot cursor version 18 invalidates retained prefixes that predate producer attribution and the corrected local-image locator kind.

Codex fork provenance is classified during the existing rollout parse. After the first child `session_meta` establishes a valid `forked_from_id`, replayed non-child metadata opens the inherited-history phase. A positive `thread_rolled_back` followed by a replacement `task_started` and then the first return to the child session id gains additive `data.rollbackOrigin:"fork"`. When the same confirmed return follows a valid child `task_started` without any rollback candidate, that existing normalized progress record instead gains structured `data.forkBoundary:{origin:"fork",parentSessionId,excludedTurns:0,firstBranchTurnId}`; this preserves a zero-exclusion fork without adding a message or misreporting a rollback. Replayed historical candidates are cleared by intervening non-child metadata or terminal task activity, and any later same-session transition remains unclassified. An unconfirmed incremental suffix is deliberately checkpointed from before its candidate so later child metadata replays and repairs it. A fork left untouched at the parent tip remains session-identified but has no authoritative turn boundary because EOF is not a completion signal. Snapshot cursor version 14 invalidates retained normalized prefixes that cannot carry this classification.

### Codex completed file changes

Ordinary Codex dumps project completed `item_completed` / `FileChange` items and, since 1.38.6, legacy `patch_apply_end` receipts into metadata-only `progress` records. A legacy receipt requires `success:true`, `status:"completed"`, its explicit active `turn_id`, a nonblank `call_id`, and valid absolute paths in `changes`. The normalized `data.type:"codex_file_change"` record carries the native owner, the exact item or call ID, and each change kind, path and optional move destination. A terminal record with a known owner and operation ID but unconfirmed status or invalid changes emits only those IDs as `codex_file_change_unconfirmed`, allowing the consumer to withhold any conflicting success. File contents, diff text and command output stay private. File metadata has its own ordering ID and leaves conversational counters and listing counts intact. See the [ccmsg tool-fact contract](../../My%20Tools/My%20Commit%20Message%20Generator/docs/architecture/tool-facts.md#codex-completed-file-changes) for attribution and compatibility.

### Codex selected-carrier metadata

Resolve SQLite's selected Codex carrier through its exact `.jsonl`/`.jsonl.zst` storage twin, with an existing plain file taking precedence. Share that resolution across listings, targeted metadata and descendant discovery; never substitute an older rollout when both selected forms are missing. Live metadata counts and first-message/tool-use facts follow validated byte/ordinal-bounded ancestry while keeping the selected carrier's logical identity and project. Metadata cache version 4 retains physical summaries separately from fingerprint-and-cutoff-bound prefix summaries, invalidates changed ancestry, and avoids reparsing unchanged ancestor prefixes on current-page append. Offline metadata remains carrier-scoped. The [provider contract and incident evidence](../../My%20Tools/My%20Commit%20Message%20Generator/docs/providers/codex-support.md#paginated-rollout-lineage) own the detailed boundaries.

The additive `codex-session-source-v1` feature and `--session-source <canonical-thread-UUID> --provider codex` command return a versioned source-only envelope containing the exact logical id, selected path and hidden/archive flags. Positively proven indexed headers avoid complete summary replay; bounded/unsupported/uncertain cases use the unchanged full ID metadata loader internally, including meta-less legacy support and ordinary ambiguity/refusal. Consumers may replace metadata only for wholly unconditional Codex prompt groups that still acquire candidates through complete native lineage proof and retain selected-source/executable hashes before/after. Conditional or mixed groups retain full metadata. This source-only after observation does not certify atomic ancestry through publication or preserve every ancillary later metadata error under intervening ancestry mutation. The strict options, prefix limits and acceptance evidence are owned by `specs/2026-10-30-codex-session-source/`.

Feature `codex-session-project-source-v1` additionally supports a bare `--include-project` on `--session-source`. Repository readers receive the current listing's `project_path` alongside the five source fields. A verified plain current carrier can supply its directory from the first header. Paginated continuations also require the listing's complete ancestor and prefix checks, with reuse of verified prefix metadata. Uncertain inputs retain the full by-ID listing path. See the [project association contract](specs/2026-10-30-codex-session-source/spec.md#project-association-for-repository-readers).

Feature `codex-indexed-session-ids-v1` provides candidate UUIDs through `--list-sessions --provider codex --indexed-ids-only`. Use `--session-source <UUID> --provider codex --include-project --require-unique-listed-id` for the selected project and source when the current listing would admit exactly one logical row. The [indexed discovery contract](specs/2026-12-08-codex-indexed-session-ids/spec.md) defines checkpoint gaps, the bounded recheck after growth, JSON transports and the full-list fallback.

### Codex subagent spawn provenance

Codex `source.subagent.thread_spawn.parent_thread_id` is the authoritative spawned-child edge and is independent of `session_meta.payload.forked_from_id`, which proves copied or referenced history. The Codex provider normalizes the source to `entrypoint:"codex-subagent"` and emits the spawn parent as `subagent_provenance.parent_session_id`; a valid child may therefore have subagent provenance while `forked_from_id` remains absent. Do not synthesize fork provenance from the spawn graph or require a fork before exposing a subagent. Metadata cache version 3 invalidates rows that predate the spawn-parent field.

The additive `codex-subagent-activity-v1` capability advertises read-only `--dump-session-subagent-activity <session-id|session-path> --provider codex`. Its schema-versioned envelope separates proven inherited normalized records, native child tasks, routed inter-agent messages and unassigned evidence without changing ordinary dump/snapshot/listing/search/export records, counts, ranges or certified identities. Boundary proof uses the first child metadata, exact spawn parent and contiguous physical ordinals; timestamps never classify inheritance. Native task IDs own grouping, overlap and duplicate identities fail closed, and adjacent structural communication metadata alone supplies `triggerTurn`. Readable agent-message text and routing survive while encrypted payloads are represented only by `encryptedPayloadUnavailable:true`; no delegated task becomes an authored user prompt. Unsupported or invalid boundary proof returns no child tasks and retains the ordinary projection as unassigned. `--output` uses atomic create-new semantics and refuses existing files. The canonical wire contract, bounds, redacted fixtures and validation evidence live in `specs/2026-10-08-codex-subagent-activity/`; task-level selection/export is deferred.

### Codex asynchronous assistant delivery

The Codex parser reads explicit asynchronous assistant deliveries from legacy `agent_message` events and paginated `item_completed(AgentMessage)` events. Preserve the delivered text and source order across fresh and incremental reads. A `final_answer` phase on either form can occur during an active task. The [ccmsg provider contract](../../My%20Tools/My%20Commit%20Message%20Generator/docs/providers/codex-support.md#asynchronous-assistant-messages) documents echo matching, structured questions, the snapshot cursor and the completion boundary.

### Codex asynchronous question replies

Canonical user input containing a complete `<send_user_message_question_reply>` carrier gains additive `data.questionReply:{toolName:"request_user_input_async",replies:[{toolCallId,questionIndex,question,answer}]}` only when every reply identifies one unique preceding native `request_user_input_async` function call, a valid question index, and the exact original question title. Whitespace surrounding the complete wrapper is accepted without changing the raw input or any answer string. Replies retain source order and verbatim answer strings, including empty answers. Duplicate call ids or reply identities, unknown or malformed fields, wrong titles or tools, out-of-range indices, quoted/extended wrappers, and mixed or multiple content blocks leave the original message unclassified. The provider preserves the raw wrapper, original timestamp, canonical `authored_user`/`steer` classification, and turn/client provenance; it neither turns the reply into a tool result nor mistakes the immediate `{"accepted":true}` acknowledgement for an answer. Cursor version 24 retains at most 64 accepted-prefix reply verdicts keyed by physical canonical-event line and raw record digest, with a digest of the final projected metadata or an explicit rejected verdict. After the ordinary complete-prefix proof, resumed parsing strictly parses the actual selected message carrier and reuses only a matching verdict whose record lies within the original accepted byte extent. New or unproven replies, changed projections, invalid proofs, and proof-budget exhaustion retain the full-parse fallback to revalidate preceding calls without storing call histories or question text in the cursor. Completed-task checkpoint advancement prunes obsolete proofs; plain and paginated snapshots share this rule. Snapshot cursor version 15 introduced this metadata, and version 23 repairs retained prefixes that missed whitespace-surrounded carriers; the session metadata cache version remains unchanged. The observed trailing-newline case and ccmsg verification are recorded in [Codex async reply support](../../My%20Tools/My%20Commit%20Message%20Generator/docs/providers/codex-support.md#asynchronous-questions-and-delayed-user-replies).

## Development Commands

This project uses `just` (a command runner). Install with `brew install just` or `cargo install just`.

### Recommended (using just)

```bash
just setup          # Install dependencies and configure build environment
just dev            # Run full Tauri app in development mode (hot reload)
just lint           # Run ESLint
just tauri-build    # Build production app (macOS universal binary, Linux native)
just test           # Run vitest in watch mode
just test-run       # Run tests once with verbose output
just sync-version   # Sync version from package.json to Cargo.toml and tauri.conf.json
```

### Alternative (using pnpm directly)

```bash
pnpm install                                    # Install dependencies
pnpm exec tauri dev                             # Development mode
pnpm exec tauri build --target universal-apple-darwin  # macOS build
pnpm exec tauri build                           # Linux/Windows build
pnpm dev                                        # Start Vite dev server only
pnpm build                                      # Build frontend with TypeScript checking
pnpm lint                                       # Run ESLint
```

### Rust test profile safety

Run `pnpm test:rust` (or `just rust-test`) from the repository root. The TypeScript runner compiles with the existing compiler, checks the profile boundary, creates a fresh temporary process profile, clears inherited provider overrides, and selects an isolated Cargo target directory. It retains the existing Cargo/Rustup caches. `pnpm test:rust nextest --profile ci`, `pnpm test:rust test --lib --filter <name>`, `pnpm test:rust test --test <fixture-target>`, `pnpm test:rust coverage` and `pnpm test:rust clippy` use the same boundary. Runner contract checks are `pnpm test:rust:check`.

`src-tauri/src/profile_paths.rs` is the only native directory and profile-environment adapter. Library modules retain upstream `dirs::…` spelling through the root's certified, crate-private compatibility alias; separate targets use the fully qualified library adapter. Unit tests and builds explicitly activated by compile-time `CCHV_TEST_PROFILE=isolated-v1` fail closed without a scoped `TestProfile`/`HomeGuard`. Fixture state is local to a thread, nested and unwind-safe; the shared blocking-worker helper propagates it only to owned workers. Unrelated threads receive no profile or inherited environment. Do not reintroduce raw native directory, process-environment or WSL discovery in application code; the renamed dependency, Clippy restrictions and runner preflight enforce this boundary. Integration test functions must acquire `TestProfile::new()` as their first statement. Plain Cargo integration execution refuses before profile work because its library is not compiled with `cfg(test)`; use the runner rather than overriding HOME or USERPROFILE.

All live diagnostics are ignored in `src-tauri/tests/live_profile.rs` and additionally require compile-time `live-v1` activation. The supported `pnpm test:rust live --acknowledge-profile-access` command (or the explicitly named `just rust-test-live`) requires acknowledgement and uses native profiles; provider session loading can update derived caches. Do not run that command as an ordinary validation gate. Ordinary debug/release and `--all-features` builds preserve native application paths unless explicitly compiled in test mode. This boundary is not an OS sandbox for arbitrary explicit paths, native APIs or third-party subprocesses. See [the owning specification](specs/2026-10-08-test-profile-isolation/spec.md) and [the activation decision](docs/adr/0001-test-profile-isolation.md).

## Branch Strategy

```
main     ← 릴리즈 전용 (사용자가 GitHub에서 보는 기본 브랜치)
develop  ← 개발 통합 (feature/* 브랜치의 머지 대상)
feature/* ← 개별 기능 (develop에서 분기, develop으로 PR)
```

### 규칙

| 브랜치 | 역할 | PR 대상 |
|--------|------|---------|
| `main` | 릴리즈된 코드만. README/docs는 현재 릴리즈 기준 | - |
| `develop` | 다음 릴리즈 작업 통합 | `main` (릴리즈 시에만) |
| `feature/*`, `fix/*` | 개별 작업 | `develop` |

### 주의사항

- **feature/fix PR은 반드시 `develop`을 base로 생성** (`main` 아님)
- `main`에 직접 머지하지 않음 — 릴리즈 시에만 `develop` → `main` 머지
- README, 스크린샷 등 사용자 문서는 릴리즈 커밋에서만 `main`에 반영

## Agent skills

mattpocock 스킬(`/triage`, `/to-issues`, `/diagnose`, `/improve-codebase-architecture` 등)이 참조하는 메타 설정.

### Issue tracker

GitHub Issues at `jhlee0409/claude-code-history-viewer`. See `docs/agents/issue-tracker.md`.

### Triage labels

Five canonical roles. `needs-info` and `wontfix` reuse existing repo labels;
`needs-triage`, `ready-for-agent`, `ready-for-human` are added in this setup.
See `docs/agents/triage-labels.md`.

### Domain docs

Single-context — one `CONTEXT.md` + `docs/adr/` at the repo root, lazily created
by `/grill-with-docs`. See `docs/agents/domain.md`.

## Version Management

This is a **Tauri desktop application** distributed via GitHub Releases (not npm).

### Single Source of Truth

**`package.json`** is the single source of truth for version numbers.

```
package.json (원본)
    ↓ just sync-version
├── src-tauri/Cargo.toml
└── src-tauri/tauri.conf.json
```

### Version Bump Guide

```bash
# 방법 1: npm version 사용 (npm 배포 아님, 버전 번호만 변경)
npm version prerelease --preid=beta --no-git-tag-version
# package.json: 1.0.0-beta.4 → 1.0.0-beta.5

# 방법 2: 수동으로 package.json 편집
# "version": "1.0.0-beta.5"

# 버전 동기화 (필수)
just sync-version
```

### Release Process

#### Phase 1: 품질 검증 (Quality Gate)

릴리즈 전 **모든 검증을 통과**해야 한다. 하나라도 실패하면 수정 후 재검증.

```bash
# ===== Frontend 검증 =====
pnpm install                    # 의존성 동기화 (lockfile 불일치 방지)
pnpm tsc --build .              # TypeScript 빌드 체크 (CI와 동일)
pnpm vitest run --reporter=verbose  # 프론트엔드 테스트
pnpm lint                       # ESLint (no-explicit-any 등)

# ===== Backend 검증 =====
pnpm test:rust                                      # Isolated Rust tests; serial libtest
cd src-tauri && cargo clippy --all-targets --all-features -- -D warnings && cd ..  # Rust 린트
cd src-tauri && cargo fmt --all -- --check && cd ..      # Rust 포맷 체크

# ===== i18n 검증 =====
pnpm run i18n:validate          # 5개 언어 키 동기화 확인 (en, ko, ja, zh-CN, zh-TW)
```

**주의사항:**
- Use `pnpm test:rust`; it enforces `cargo test -- --test-threads=1` and isolated integration compilation. Serialization remains required for other process-global test state; profile overrides themselves are thread-local.
- `pnpm install` 생략 시 lockfile과 node_modules 불일치로 빌드 실패 가능
- lint에서 `@typescript-eslint/no-explicit-any` 에러 발생 시 `as unknown as TargetType` 패턴 사용

#### Phase 2: 변경사항 분석 및 버전 결정

```bash
# 마지막 릴리즈 이후 커밋 수 확인
git log $(git tag --sort=-version:refname | head -1)..HEAD --oneline | wc -l

# 변경사항 요약 확인
git log $(git tag --sort=-version:refname | head -1)..HEAD --oneline
```

**버전 결정 기준 (SemVer):**
| 변경 유형 | 버전 | 예시 |
|-----------|------|------|
| 버그 수정만 | patch (x.y.Z) | 1.3.0 → 1.3.1 |
| 새 기능 추가 | minor (x.Y.0) | 1.3.0 → 1.4.0 |
| 호환성 깨지는 변경 | major (X.0.0) | 1.3.0 → 2.0.0 |

#### Phase 3: 버전 범프 및 커밋 (develop → main)

```bash
# 1. develop에서 최종 확인
git checkout develop
pnpm tsc --build . && pnpm vitest run

# 2. main으로 머지
git checkout main
git pull origin main
git merge develop

# 3. 버전 업데이트
npm version <version> --no-git-tag-version
# 예: npm version 1.3.1 --no-git-tag-version

# 4. 버전 동기화 (package.json → Cargo.toml + tauri.conf.json)
just sync-version

# 5. 최종 빌드 확인 (동기화 후 Cargo.toml 변경 반영)
pnpm tsc --build . && pnpm vitest run

# 6. 커밋 및 태그 (main 브랜치에서)
git add -A
git commit -m "chore: release v1.3.1"
git tag v1.3.1
git push && git push --tags

# 7. develop에 릴리즈 커밋 역머지
git checkout develop
git merge main
git push
```

#### Phase 4: 릴리즈 발행 확인

태그 푸시 후 GitHub Actions (`updater-release.yml`)가 자동 실행:
1. 멀티플랫폼 빌드 (macOS universal, Windows x64, Linux x64)
2. `latest.json` 생성 (Tauri 업데이터용, 서명 포함)
3. GitHub Release 발행 (자동 릴리즈 노트)

```bash
# 워크플로우 상태 확인
gh run list --workflow=updater-release.yml --limit=1

# 릴리즈 확인
gh release view v1.3.1

# 릴리즈 노트 수동 업데이트 (필요시)
gh release edit v1.3.1 --notes-file /path/to/notes.md
```

**릴리즈 후 확인사항:**
- [ ] 3개 플랫폼 바이너리 모두 첨부됨 (.dmg, .exe, .AppImage)
- [ ] `latest.json`이 첨부됨 (자동 업데이트용)
- [ ] `latest.json` 내 `platforms` 에 darwin-aarch64, darwin-x86_64, linux-x86_64, windows-x86_64 포함
- [ ] 각 플랫폼의 `.sig` 서명 파일 존재
- [ ] **README.md 업데이트** — 새 기능, 변경된 스크린샷, 버전 배지 등 반영

#### 트러블슈팅

| 문제 | 원인 | 해결 |
|------|------|------|
| CI에서 pnpm 버전 충돌 | `pnpm/action-setup`의 `version` 필드와 `package.json`의 `packageManager` 충돌 | 워크플로우에서 `version` 제거 (packageManager 자동 감지) |
| Plain Cargo integration tests refuse to start | The linked production library lacks isolated test activation | Use `pnpm test:rust`; do not add ambient home overrides |
| 릴리즈 중복 생성 | 수동 `gh release create` + 워크플로우 자동 생성 | 수동 생성 금지, 워크플로우에 위임 |
| 자동 업데이트 시 에러 플래시 | `relaunch()` 전 바이너리 교체로 UI 크래시 | `isRestarting` 상태로 오버레이 표시 후 500ms 딜레이 |
| `pnpm install` 후에도 모듈 못 찾음 | lockfile과 실제 node_modules 불일치 | `rm -rf node_modules && pnpm install` |

### Auto-Update System

- **업데이트 체크**: `src-tauri/src/commands/update.rs`
- **프론트엔드 훅**: `src/hooks/useGitHubUpdater.ts`, `src/hooks/useSmartUpdater.ts`
- **Tauri 설정**: `src-tauri/tauri.conf.json` (updater plugin)
- **CI/CD**: `.github/workflows/updater-release.yml`

## Architecture

### Data Flow

```
Claude Code:        ~/.claude/projects/[project]/*.jsonl                              ─┐
Codex CLI:          ~/.codex/sessions/**/rollout-*.jsonl                               │
OpenCode:           ~/.local/share/opencode/storage/                                   │
Copilot CLI:        ~/.copilot/session-state/<id>/events.jsonl   (workspace.yaml:      ├→ Rust Backend → Tauri IPC → React Frontend → Virtual List
Copilot Desktop:    ~/.copilot/session-state/<id>/events.jsonl    client_name routes)  │
VS Code Copilot:    <UserData>/{workspaceStorage/<hash>/chatSessions,                  │
                              globalStorage/emptyWindowChatSessions}/*.jsonl           ─┘
```

### Frontend (React + TypeScript)

- **State Management**: Uses Zustand store in `src/store/useAppStore.ts`
- **Components**: Located in `src/components/`
  - `MessageViewer.tsx` - Displays messages with virtual scrolling for performance
  - `ProjectTree.tsx` - Shows project/session hierarchy
  - `contentRenderer.tsx` - Handles rendering of different content types
  - `messageRenderer.tsx` - Renders tool use, tool results, and message content
- **API Integration**: Frontend communicates with Rust backend via Tauri's IPC commands
- **Virtual Scrolling**: Uses react-window for efficient rendering of large message lists

### Backend (Rust + Tauri)

- **Main Commands** (in `src-tauri/src/lib.rs`):
  - `get_claude_folder_path` - Locates user's `.claude` directory
  - `scan_projects` - Scans for all Claude projects
  - `load_project_sessions` - Loads sessions for a specific project
  - `load_session_messages` - Loads messages from a JSONL file
  - `search_messages` - Searches across all messages
- **Data Structure**: Reads JSONL files containing conversation history from `~/.claude/projects/`

## i18n Structure (Internationalization)

### File Structure (Namespace 기반)

LLM이 파악하기 좋은 namespace 기반 구조로 분리됨 (각 파일 2-40KB):

```
src/i18n/
├── index.ts                  # i18n configuration (namespace 병합)
├── useAppTranslation.ts      # Type-safe custom hook
├── types.generated.ts        # Auto-generated types (DO NOT EDIT)
└── locales/
    ├── en/                   # English (1392 keys total)
    │   ├── common.json       # 공통 UI (~99 keys)
    │   ├── analytics.json    # 분석 대시보드 (~132 keys)
    │   ├── session.json      # 세션/프로젝트 (~116 keys)
    │   ├── settings.json     # 설정 관리자 (~501 keys)
    │   ├── tools.json        # 도구 관련 (~69 keys)
    │   ├── error.json        # 에러 메시지 (~37 keys)
    │   ├── message.json      # 메시지 뷰어 (~66 keys)
    │   ├── renderers.json    # 렌더러 컴포넌트 (~255 keys)
    │   ├── update.json       # 업데이트 관련 (~65 keys)
    │   ├── feedback.json     # 피드백 (~32 keys)
    │   └── recentEdits.json  # 최근 편집 (~20 keys)
    ├── ko/                   # Korean (동일 구조)
    ├── ja/                   # Japanese (동일 구조)
    ├── zh-CN/                # Simplified Chinese (동일 구조)
    └── zh-TW/                # Traditional Chinese (동일 구조)
```

### Namespace 구조의 장점

1. **LLM 친화적**: 각 namespace 파일이 단일 컨텍스트에서 처리 가능한 크기
2. **관심사 분리**: 특정 기능 수정 시 해당 namespace 파일만 변경
3. **병렬 번역 가능**: 여러 기능을 독립적으로 번역 작업 가능
4. **기존 호환성**: `t('prefix.key')` 형식 그대로 동작

### Key Structure (Flat with Dot Notation)

각 namespace 파일 내에서 dot notation 사용:

```json
// locales/en/common.json
{
  "common.appName": "Claude Code History Viewer",
  "common.loading": "Loading...",
  "common.cancel": "Cancel"
}

// locales/en/analytics.json
{
  "analytics.dashboard": "Analytics Dashboard",
  "analytics.tokenUsage": "Token Usage"
}
```

### Namespace → Prefix 매핑

| Namespace | 포함 Prefix | Keys |
|-----------|-------------|------|
| `common` | common, status, time, copyButton | ~99 |
| `analytics` | analytics | ~132 |
| `session` | session, project | ~116 |
| `settings` | settingsManager, settings, folderPicker | ~501 |
| `tools` | tools, toolResult, toolUseRenderer, collapsibleToolResult | ~69 |
| `error` | error | ~37 |
| `message` | message, messages, messageViewer, messageContentDisplay | ~66 |
| `renderers` | advancedTextDiff, agentProgressGroup, agentTaskGroup, assistantMessageDetails, bashCodeExecutionToolResultRenderer, captureMode, citationRenderer, claudeContentArrayRenderer, claudeSessionHistoryRenderer, claudeToolUseDisplay, codeExecutionToolResultRenderer, codebaseContextRenderer, commandOutputDisplay, commandRenderer, contentArray, diffViewer, fileContent, fileEditRenderer, fileHistorySnapshotRenderer, fileListRenderer, gitWorkflowRenderer, globalSearch, imageRenderer, mcpRenderer, progressRenderer, queueOperationRenderer, structuredPatch, summaryMessageRenderer, systemMessageRenderer, taskNotification, taskOperation, terminalStreamRenderer, textEditorCodeExecutionToolResultRenderer, thinkingRenderer, toolSearchToolResultRenderer, webFetchToolResultRenderer, webSearchRenderer | ~255 |
| `update` | updateModal, updateSettingsModal, simpleUpdateModal 등 | ~65 |
| `feedback` | feedback | ~32 |
| `recentEdits` | recentEdits | ~20 |

### Usage in Components

```typescript
import { useTranslation } from 'react-i18next';

const MyComponent = () => {
  const { t } = useTranslation();

  return (
    <div>
      <h1>{t('common.appName')}</h1>
      <p>{t('session.title')}</p>
      <button>{t('common.cancel')}</button>
    </div>
  );
};
```

### i18n Scripts

```bash
pnpm run generate:i18n-types  # Regenerate types after adding keys
pnpm run i18n:validate        # Validate keys across all languages
pnpm run i18n:sync            # Sync keys across all languages
```

### Adding New Messages

1. **해당 namespace의 모든 언어 파일에 키 추가**:
   ```json
   // locales/en/common.json
   { "common.newKey": "New feature text" }

   // locales/ko/common.json
   { "common.newKey": "새 기능 텍스트" }
   // ... repeat for ja, zh-CN, zh-TW
   ```

2. **타입 재생성**:
   ```bash
   pnpm run generate:i18n-types
   ```

3. **검증**:
   ```bash
   pnpm run i18n:validate
   ```

### Adding New Language

1. 새 언어 디렉토리 생성 및 en 디렉토리 복사: `cp -r locales/en locales/es`
2. 각 namespace 파일 번역
3. `src/i18n/index.ts`에 언어 추가 (모든 namespace import)

### Key Sync Verification

```bash
# 검증 스크립트 실행
node scripts/validate-i18n.mjs
```

## Raw Message Structure

The application reads `.jsonl` files where each line is a JSON object representing a single message. The core structure is as follows:

```json
{
  "uuid": "...",
  "parentUuid": "...",
  "sessionId": "...",
  "timestamp": "...",
  "type": "user" | "assistant" | "system" | "summary",
  "message": { ... },
  "toolUse": { ... },
  "toolUseResult": { ... },
  "isSidechain": false
}
```

### The `message` Field

The `message` field is a nested JSON object. Its structure varies depending on the message `type`.

**For `user` messages:**

```json
{
  "message": {
    "role": "user",
    "content": "..." // or ContentItem[]
  }
}
```

**For `assistant` messages:**

Assistant messages contain additional metadata within the `message` object:

```json
{
  "message": {
    "id": "msg_...",
    "role": "assistant",
    "model": "claude-opus-4-20250514",
    "content": [...],
    "stop_reason": "tool_use" | "end_turn" | null,
    "usage": {
      "input_tokens": 123,
      "output_tokens": 456,
      "cache_creation_input_tokens": 20238,
      "cache_read_input_tokens": 0,
      "service_tier": "standard"
    }
  }
}
```

- **`id`, `model`, `stop_reason`, `usage`**: These fields are typically present only in assistant messages.
- **`usage` object**: Contains detailed token counts, including cache-related metrics.

## Key Implementation Details

- The app expects Claude conversation data in `~/.claude/projects/[project-name]/*.jsonl`
- Each JSONL file represents a session with one JSON message per line
- Messages can contain tool use results and error information
- The UI is primarily in Korean.션, etc.)
- Virtual scrolling is implemented for performance with large message lists
- Pagination is used to load messages in batches (100 messages per page)
- Message tree structure is flattened for virtual scrolling while preserving parent-child relationships
- Frontend and Rust test suites exist; follow the canonical test commands and Rust profile safety above.

### CLI flags

- `--serve [--port N] [--host H] [--dist D] [--token T | --no-auth]` — WebUI headless mode (requires `webui-server` feature build). Parsed in `src-tauri/src/lib.rs::run_server`.
- `--session <uuid|uuid-prefix>` — preload a specific session at GUI startup. UUID regex accepts 8-36 hex-or-dash chars. Parsed in `src-tauri/src/cli.rs::parse_session_hint`, delivered to the frontend via the `get_startup_session_hint` Tauri command, resolved in `src/lib/preloadSession.ts`. A race guard inside `preloadSessionFromCli` respects user navigation made mid-scan.
- `--export <session-id|/abs/path.jsonl> [--format html|json] [--output <file>]` — **headless** session export (no GUI/webview); writes to `--output` or stdout, then exits. Dispatched first in `src-tauri/src/lib.rs::run`. Session ids resolve under `~/.claude/projects` (id prefix accepted when unambiguous). HTML rendering lives in `src-tauri/src/export.rs`, a Rust port of `src/services/export/{contentExtractor,htmlExporter}.ts` (markdown via `comrak`); keep the two in sync when adding content types.
- `--dump-session-snapshot <session-id|session-path> [--provider <name>] [--cursor <opaque-token>] [--format json] [--output <file>]` — additive cursor-aware normalized refresh surface, advertised as `dump-session-snapshot` by `--capabilities`. With no cursor, providers return a discriminated `kind:"full"` envelope. A cursor-bearing `full` or `replace` also emits `cursorReplaceFrom`, the authoritative normalized boundary owned by the returned cursor; on `replace`, the existing `replaceFrom` remains the boundary applied by that response, so consumers can apply the current suffix and compact retained state for the next one without decoding the opaque cursor. Codex plain rollouts can return `kind:"unchanged"` or an exact `kind:"replace"` suffix after validating an opaque provider-owned cursor, hashing the complete previously accepted source prefix, and resuming from a completed-turn parser checkpoint. Claude does the same from a verified ordinary-authored-user boundary with explicit late tool-result and backward-parent fallback. Copilot CLI/Desktop and VS Code first replay and finalize the complete authoritative source, then return `unchanged` or a suffix only when the previous cursor's retained normalized-prefix digest is byte-identical; arbitrary earlier patches, late tool completion, parent-chain changes, checkpoint regression, and cursor/path/surface mismatch return a complete result. Copilot therefore avoids retained-prefix transfer and downstream reconstruction but does not yet skip provider replay. Rewrites, shrinks, incompatible cursors, compressed rollouts, unsafe backward references, and uncertain reads return an ordinary successful full result with a diagnostic `reason`; they do not weaken verification. The existing `--dump-session` bare-array contract is unchanged.
- `--audit-codex-authorship <absolute-rollout-path> --app-server-response <absolute-json-path> [--format json] [--output <new-file>]` is an opt-in differential check advertised by `--capabilities`. It compares the normal Codex parser's ordered physical turn identities and authored `(client identity, turn identity, authored_user/steer)` projection with a separately obtained app-server `thread/read` response. Exit 0 and `status:"match"` require a `schemaVersion:1` capture shaped as `{"schemaVersion":1,"rollout":{"threadId":"...","sha256":"...","length":123},"appServer":{"cliVersion":"...","response":{...}}}` whose asserted thread id, exact rollout byte length, and SHA-256 match the stable file read by the audit; every turn must also carry explicit `itemsView:"full"` and a concrete `items` array. Bare result/JSON-RPC captures, changing rollouts, active or incomplete turns, missing/duplicate identities, unfamiliar app-server item types, and authorship-corridor protocol-drift diagnostics are inconclusive and exit 1. Requiring `itemsView:"full"` is deliberately stricter than the general `thread/read` contract: an implementation that omits it may produce a safe false-negative rather than an unverifiable match. The envelope is an integrity binding, not a capture-time attestation: obtain it through a trusted collector that hashes the rollout immediately before and after `thread/read`, and treat a collector that merely wraps an older response as untrusted. Both inputs must be absolute regular paths without symlink/reparse components, the rollout must be a currently discoverable Codex carrier under the active or archived roots, and the response is size-bounded before and after reading. Reports emit only opaque SHA-256 identity and validated-CLI-version digests, counts, source line numbers, and typed reason codes—never provider-controlled strings, transcript content, raw payloads, hashes from the capture, or either input path. `--output` uses atomic create-new semantics and refuses every existing path, including either input, so the audit cannot overwrite source evidence. Ordinary dumps, snapshots, caches, and UI behavior do not consume this sidecar.
- Claude headless dumps read only the selected JSONL carrier. They preserve `isSidechain` on records already present in that carrier, so directly dumping a discovered subagent file lets a consumer include or exclude its sidechain records; dumping the parent session does not discover or merge sibling `<session-id>/subagents/*.jsonl` files. The read-only `--list-session-subagents <session-id|session-path> --provider claude` headless command reuses `get_session_subagents` discovery and emits regular and workflow child metadata. A regular child gains `spawned_at` only when its sibling `agent-*.meta.json` supplies a non-empty `toolUseId` that uniquely matches an `Agent` or legacy `Task` tool call in the normalized parent; missing, malformed, wrong-tool, or duplicate evidence leaves it unset. The command also retains `agent_id`, `file_path`, child timestamps, optional `tool_use_id`, and optional `workflow_run_id`. The additive `codex-session-subagents-v1` feature extends the same command to `--provider codex` with a canonical native parent id: walk current active/archive rollout names, reuse fingerprint-matching listing-cache relationship fields or read only the first authenticated `session_meta` header, honor SQLite-selected paginated carriers, and return the direct-plus-recursive descendant relation rows without provider-wide titles, summaries, counts, or message metadata. Both provider paths expose relations for consumers such as ccmsg without merging child prose or tool streams into the parent; do not describe complete headless loading as globally pre-filtering sidechains.
- `--list-backup-sessions <absolute-payload-root> --provider <claude|codex|copilot|hermes>` and `--dump-backup-session <payload-relative-session-path> --backup-root <absolute-payload-root> --provider <...>` are the explicit read-only offline backup protocol advertised by `--capabilities`. They enumerate only recognized payload-relative provider carriers and parse metadata/messages through uncached path-specific loaders, without consulting current provider roots, live editor state, or ordinary provider caches. Both commands require regular absolute roots, reject symlinks and traversal component by component, canonicalize every accepted path beneath the payload root, and validate the provider before walking. Supported surfaces are Claude projects, Codex active/archived sessions, Copilot CLI/Desktop sessions, Copilot VS Code workspace/global session stores, and Hermes standalone databases in `default/state.db` or `profiles/<encoded-name>/state.db`. Hermes additionally requires `--backup-session-id <exact-native-id>` when dumping because one database contains several sessions; see the owning Hermes backup specification for strict layout, source inventory and immutable validation. Keep this isolation boundary explicit; do not route backup browsing through ordinary `--list-sessions` or `--dump-session` resolution.
- Headless `claude-session-archive-v1` reports Claude Code VS Code's `Anthropic.claude-code.hiddenSessionIds` membership as `is_archived` in listing and targeted metadata, including teleported stubs. `is_hidden` remains populated as the legacy wire marker for older consumers; current consumers should present Archive rather than Deleted. `--archive-session <exact-native-session-id> --provider claude` and `--unarchive-session <exact-native-session-id> --provider claude` update only existing extension-state rows across installed VS Code-family flavors and return `{session_id,archived,stores_updated,stores_unchanged,stores_unavailable}`. Unarchive removes every selected-ID occurrence and records `sessionUnarchivedAt[id]` in the same immediate transaction, preserving only native finite numeric grace entries newer than 14 days and preserving unrelated state. Invalid state refuses that store, and unavailable stores remain explicit even after another store succeeds. The new commands require each owning editor flavor to be fully stopped before writing because its in-memory state can overwrite an external edit. The legacy `--hide-session` flag and response stay compatible, and Copilot retains its existing exact owning-session-path contract. Archive never removes transcripts and is independent of Claude's age-based disk cleanup. See `specs/2026-10-05-claude-session-archives/spec.md` for the scoped contract and validation boundary.
- Claude session metadata uses the same effective title as Claude Code: the latest manual `/rename` or `/branch` name wins, followed by the first non-empty `ai-title`, the legacy `type:"summary"` value, and only then the existing first-user/first-assistant/last-user preview fallbacks. Generated and legacy titles keep `is_renamed:false`. Both metadata phases capture `ai-title` before the conversational allowlist drops it, incremental/cache state retains it, and metadata cache version 18 retains the generated/fallback baseline plus chronological rename transitions. The optional provider-neutral `title_history` field lists trustworthy earlier effective titles oldest-first and excludes the current title. Claude reconstructs it from append-only rename/custom-title records, Codex combines preview/derived SQLite baselines with chronological `session_index.jsonl` names and the authoritative current SQLite state, and Copilot VS Code replays `customTitle` snapshot/patch records including resets. Unsupported or current-only providers serialize no history, and isolated Codex backup reads do not consult live external indexes or SQLite.
- `--list-sessions --provider codex [--output <file>]` joins each Codex thread id against `$CODEX_HOME/external_agent_session_imports.json`, Codex's authoritative external-agent import ledger. Imported rows gain `is_imported:true` and, when the private `source_path` identifies a known provider root, an `imported_from` label. It also exposes the optional `forked_from_id` recorded by the rollout's **first** `session_meta`; later replayed metadata in a fork cannot override either the child identity or its immediate parent. A downstream fork therefore preserves one direct edge per session (`child → parent → ancestor`) rather than flattening the lineage. String `source` values retain the existing provider-qualified entrypoint mapping, while the authoritative structured `source.subagent.thread_spawn` shape becomes `entrypoint:"codex-subagent"`; unknown structured variants remain unset. Paginated compound filenames encode a stable logical thread id before `_` and a distinct immutable rollout id after it. Unscoped Codex listing walks active and archived rollout roots once, groups canonical paginated carriers by logical id, selects the valid `state_5.sqlite.threads.rollout_path`, and otherwise uses deterministic filename order only when no applicable paginated database selection exists; native title resolution also follows that storage generation, preferring a paginated row's non-empty `threads.name` over its derived `title`, while legacy rows retain the distinct-title then `session_index.jsonl` compatibility precedence and older schemas without the new columns remain readable. The metadata cache is version 4 and persists rollout-derived `SessionInfo` keyed by root-relative carrier path plus high-resolution mtime and size. Cold parses are cached only when before/after fingerprints match; version/corruption/stat/write failures fail open to parsing, vanished or suppressed carriers are evicted, native titles/import-ledger state/archive-root provenance remain live overlays, and the cache is never continuity evidence for normalized message snapshots. Provider-wide cache replacement and targeted cache merging share a cross-process lock; a targeted stable miss re-reads the latest cache and rechecks its fingerprint/discoverability while locked, so concurrent targets do not evict one another. The optional headless-v1 `--session-metadata <session-id|session-path> --provider <name>` command emits one field-equivalent flattened listing row or JSON `null`; a selected paginated carrier remains a row and its superseded carrier returns `null`, which requires the Codex path to consult SQLite or scan canonical sibling filenames. Absolute Codex rollout paths and live Copilot CLI/Desktop `events.jsonl` or VS Code `chatSessions` carriers take provider-owned direct paths with exact lexical containment, symlink/reparse rejection, and canonical confinement. Canonical full Copilot UUIDs also take a targeted route: CLI/Desktop probes only `session-state/<id>/events.jsonl`, while VS Code enumerates workspace directory names and probes only `<id>.jsonl` in each workspace and empty-window store. The UUID is validated before path construction, exact candidates retain live workspace/classifier overlays and ordinary selector precedence, and a missing candidate falls back to the authoritative provider-wide listing; prefixes and noncanonical legacy ids remain wide by design. Copilot VS Code direct reads reuse a versioned high-resolution carrier cache whose provider-wide rebuilds and targeted one-entry merges share a cross-process lock, while `workspace.json` identity and `state.vscdb` orphan/archive/pin flags remain live. The private Codex import source path is never emitted; missing or malformed optional metadata degrades to an ordinary native session.
- Canonical lowercase Codex UUID selectors now take a true targeted `--session-metadata` path. The provider first follows `state_5.sqlite`'s selected paginated carrier when present, translating Codex's provider-owned Windows `\\?\` drive/UNC representation before the unchanged exact-path confinement checks; otherwise it walks provider-owned rollout filenames, chooses the newest exact logical-id carrier only for one paginated lineage, and delegates to the confined exact-path loader. Multiple legacy rows with the same exact native id preserve the established ambiguity instead of silently selecting one. It never parses unrelated rollout bodies, while noncanonical ids and prefixes retain the provider-wide selector semantics. Focused tests require one complete metadata parse for the selected ordinary rollout, retained ambiguity for duplicate legacy rows, and the SQLite-selected current carrier for paginated threads, including the real verbatim SQLite form on Windows.
- The full listing and targeted Codex metadata lookup share a private append checkpoint for plain rollouts of at least 8 MiB. After growth, they verify the file creation stamp, complete JSONL boundary and a BLAKE3 digest covering the entire saved prefix and its listing state. They then apply the appended records with the ordinary metadata parser. A missing proof, incomplete final line, truncation, compression, or changed prefix triggers a full scan. The cache is published only for a stable read. Native title, import and visibility overlays are still read for each lookup.
- Codex child-agent rows additionally expose optional `subagent_provenance:{spawned_at,parent_session_id?,agent_path,agent_nickname?}`. This object is derived only from the structurally recognized `source.subagent.thread_spawn` on the rollout's **first** `session_meta`; `spawned_at` is that record's top-level RFC 3339 timestamp, `parent_session_id` is the non-empty authenticated spawn parent, `agent_path` must be non-empty, and a malformed or blank nickname is omitted. Missing, malformed, unknown, or replayed metadata never fabricates provenance. The spawn parent is independent of the optional `forked_from_id` history edge, so consumers can traverse spawned descendants while using `spawned_at` to exclude inherited pre-spawn history without manufacturing a history fork.
- Copilot VS Code `--dump-session` emits one synthetic `subtype:"compact_summary"` record for each logical non-empty `requests[].result.metadata.summaries[]` entry. It collapses only entries with the same non-empty `toolCallRoundId` and byte-identical text; distinct ids, missing ids, or conflicting text remain separate in source order. The flat `metadata.summary` is used only when the structured array contains no non-empty text. This is dump-path normalization and does not require a metadata-cache version bump.
- Copilot VS Code hidden `copilot_replaceString` response parts can omit `invocationMessage.uris` even though `requests[].result.metadata.toolCallRounds[].toolCalls[]` retains the original `replace_string_in_file` arguments. `--dump-session` uses one uniquely correlated exact/native-suffixed call id as a fallback and projects only non-empty `filePath` into `tool_use.input.path`; the serialized URI remains authoritative when present, while missing, malformed, wrong-name, or ambiguous metadata fails closed. This is dump-path normalization and does not require a metadata-cache version bump.
- Copilot VS Code `copilot_findFiles` and `copilot_findTextInFiles` response parts retain only a prose `invocationMessage`, while `requests[].result.metadata.toolCallRounds[].toolCalls[]` retains `file_search.query` and `grep_search.query` / optional `includePattern` / optional `isRegexp`. `--dump-session` recovers only those allowlisted primitive fields from one uniquely correlated exact/native-suffixed call with the expected native name, accepting object or JSON-string arguments. Existing input fields remain authoritative; empty required fields, malformed arguments or optional types, wrong names, and ambiguous matches fail closed, while unrelated metadata fields are ignored. This changes only dump/snapshot normalization, so the provider metadata cache stays valid; an older Copilot snapshot whose retained normalized prefix differs safely returns a complete result through the existing prefix-digest check, so the cursor version remains unchanged.
- Copilot VS Code completed `toolInvocationSerialized` response parts can omit `pastTenseMessage` even though `requests[].result.metadata.toolCallResults` retains the authoritative result under the exact call id or its native `__vscode-*` suffix. `--dump-session` uses one uniquely correlated metadata entry only when the serialized result text is empty, accepts either one non-empty direct string or one flat serialized text-node tree, and emits at most one `tool_result` per call id even when VS Code retained duplicate invocation snapshots. Serialized result text remains authoritative; ambiguous ids, multiple content entries, nested nodes, line-break nodes, and unknown value shapes fail closed. This changes only dump/snapshot normalization, so the provider metadata cache stays valid; an older Copilot snapshot whose retained normalized prefix differs safely returns a complete result through the existing prefix-digest check, so the cursor version also remains unchanged.
- Copilot VS Code `completionTokens:0` on a non-empty visible assistant response is an unavailable-accounting sentinel used by some third-party model adapters, not authoritative zero usage. `--dump-session` omits `usage` for that response while preserving every positive recorded completion count. This is dump-path normalization and does not require a metadata-cache version bump.
- Codex `--dump-session` merges each result onto its matching tool call. When an `apply_patch` result reports the provider's known verification or invalid-patch failure prefix, the normalized `tool_result` gains `is_error:true`; successful results and similarly worded results from other tools remain unchanged.
- Codex `--dump-session` follows app-server's positive conversation projection. Legacy `event_msg.user_message` and paginated `event_msg.item_completed` records carrying `item.type:"UserMessage"` are authoritative visible input; the first canonical input in a provider turn gains `subtype:"authored_user"` and later canonical input in that turn gains `subtype:"steer"`. Ordinary user-role `response_item` records are model-history input and remain preserved as `subtype:"injected_context"`, never independently visible conversation turns. An exact latest-response text match may reuse the raw row to retain richer content, timestamps, or prompt-artifact metadata, but failed or ambiguous matching cannot hide the canonical event or promote an unmatched raw record. Canonical legacy events retain non-empty `client_id` as `data.clientMessageId`; explicit or active turn ownership is retained as `data.providerTurnId`; paginated events preserve their canonical item id, client id, content, and turn id. The sole raw user-role exception is the provider's exact XML `<hook_prompt hook_run_id="…">…</hook_prompt>` carrier: every content block must be `input_text`, every block must parse as the complete XML element with a non-empty hook id, and the normalized record uses `subtype:"hook_prompt"` plus safe fragment metadata. Wrapper lookalikes remain raw-only. Provider-turn lanes, terminal-context diagnostics, and quiescent snapshot checkpointing remain in place for enrichment and incremental replay, but ambiguity now affects only provenance diagnostics rather than default visibility. Snapshot cursor version 9 forces older clients through the existing safe full-reparse fallback. Session previews still prefer the first canonical user event while legacy event-less rollouts retain their first response-item fallback, and `message_count` semantics are unchanged.
- Headless `stable-record-ref-v1` adds optional top-level `recordRef:{version:1,scope:"session",scheme,id}` metadata without changing headless API v1. Claude certifies only ordinary authored user boundaries whose raw JSONL record carries a non-empty native `uuid`, using scheme `claude-message`; Codex certifies only canonical `authored_user` and `steer` records whose paginated user item or exactly matched user-role `response_item` carries a non-empty native id, using scheme `codex-response-item`. Normalized UUID fallbacks, counters, positions, `providerTurnId`, `clientMessageId`, injected context, queued/local/compaction/interruption/tool-result users, and other synthetic records remain uncertified. Provider-neutral finalization clears every colliding ref in a complete emitted message vector instead of selecting a winner. Claude snapshot cursor version `2` and Codex snapshot cursor version `22` force older retained prefixes through complete fallback so they cannot omit this field.
- Codex paginated continuation loading treats `history_base.thread_id` as the preceding immutable rollout id, not another logical listing row. Live dumps recursively prepend only the validated `end_byte_offset` / `end_ordinal_exclusive` prefix from each active or archived ancestor, seed parser identity from the selected carrier before replaying that ancestry, and reject missing, ambiguous, cyclic, non-paginated, filename/metadata-mismatched, split-record, or ordinal-inconsistent lineages. Search iterates only selected logical rows, so neither duplicate carrier results nor post-cutoff superseded messages survive. A snapshot whose selected carrier is plain JSONL binds every canonical lineage path, bounded byte length, and BLAKE3 digest into cursor version 21. Refresh re-verifies every bounded prefix, ignores post-cutoff ancestor suffixes, returns `unchanged` without replay, and resumes an appended selected carrier from the provider-owned safe checkpoint for an exact replacement. An eligible changed refresh captures only the selected-carrier checkpoint window into a fallibly allocated buffer of at most 64 MiB, then parses and hashes that owned window. It verifies the original current-prefix digest using the same captured old tail, extends the hash over every newly accepted byte, and re-stats every carrier before publishing instead of rematerializing the complete logical lineage. Concurrent growth of the selected carrier is accepted only after reopening its canonical path and verifying the complete bounded accepted-prefix digest, including the new delta; continued appends beyond that bound remain for the next refresh. Shrinkage, same-length metadata changes, accepted-prefix mismatch, invalid newline boundaries, changed ancestry, oversized windows and allocation failure retain the complete fallback. This proves the accepted prefix rather than latest EOF or atomic multi-file freshness; clients must still withhold a filesystem freshness fingerprint when before/after observations differ. The cursor retains the checkpoint's logical source-line coordinate so resumed diagnostics remain exact after the current-carrier window is rebased. When incomplete older task lanes survive past a later task's terminal record, the checkpoint retains their bounded ownership and ambiguity state instead of pinning the replacement boundary to the abandoned prefix; any later structural reference to a detached lane fails closed through the complete projection. A checkpoint in ancestry, changed accepted ancestry or current-carrier bytes, compressed current storage, malformed detached state, or any other unsafe checkpoint also returns the complete projection. The headless envelope exposes the cursor-owned carrier paths as additive `sourceDependencies` so a client can establish its own complete filesystem-identity proof without interpreting the lineage. Offline backup reads remain confined to one supplied carrier and never resolve a missing ancestor from live storage.
- Headless `supplemental-history-v1` adds the separate Codex-only `--dump-session-history <session-id|session-path> --provider codex` command without changing the ordinary dump, snapshot, listing, search, or backup surfaces. The feature name identifies a provider-discriminated envelope that other adapters may implement later; its current command contract accepts only Codex. Its schema-versioned envelope identifies the stable logical session and returns `primary` as the exact ordinary finalized projection plus one oldest-to-newest `supplemental` group per non-empty same-thread post-`history_base` tail. Each group binds normalized messages to an immutable rollout id, accepted-prefix and tail byte/ordinal bounds, a whole-carrier BLAKE3 fingerprint over decoded JSONL bytes, and required certified `recordRef` anchors on both sides of the primary insertion boundary; canonical paths are never emitted. Cross-thread fork ancestry remains primary-only. Missing or ambiguous carriers, cycles, metadata disagreement, split cutoffs, malformed or non-contiguous tail records, incomplete parser checkpoints, cross-boundary normalization, uncertified authored input, missing anchors, duplicate certified identities, source changes, more than 64 groups, more than 512 MiB of captured decoded carrier data, or more than 2 GiB of bounded replay work reject the complete history export while the unchanged ordinary dump remains available.
- Codex `--dump-session` correlates the provider's usual top-level `compacted` record and later `event_msg.context_compacted` notification as one logical compaction. The authoritative record becomes one `compact_boundary`; the companion is suppressed only across the exact `world_state` / `turn_context` / `thread_settings_applied` / token-count bookkeeping sequence. A standalone notification remains `microcompact_boundary`, and unrelated activity cancels correlation. The same streaming rule applies to full and cursor-resumed parses.
- Codex `--dump-session` treats a cumulative token snapshot whose output total has not advanced as bookkeeping rather than a zero-token assistant invocation. Any input/cache delta remains pending and is combined with the next positive-output delta before being attached to the actual assistant record, so compaction and turn-boundary snapshots cannot create false visible zero-usage messages or lose their input-side accounting.
- Codex `--dump-session` adds a provenance-bearing `inference.cost` credit estimate to usage-bearing assistant records only when the rollout supplies a supported exact OpenAI model, a recognized standard/Fast service tier, and a non-empty ChatGPT `rate_limits.plan_type`. The calculation separates cached input from ordinary input, treats reasoning as part of output rather than charging it twice, maps persisted `priority` to configured Fast mode, and pins the published credit rates to `rateCardVersion:"2026-07-31"`. API-key/custom providers, unknown models or tiers, missing billing evidence, and unpriced features remain unset; the provider-reported `costUSD` field retains its independent authoritative meaning.
- User-authorship provenance advanced the opaque Codex snapshot cursor version to `3`; zero-output token-bookkeeping handling advanced it to `4`; prompt-artifact metadata advanced it to `5`; physical-turn/client provenance and strict terminal-sequence invalidation advanced it to `6`; interleaved developer context advanced it to `7`; overlapping-task authorship isolation advanced it to `8`; app-server-compatible positive user projection advanced it to `9`; provider-neutral interruption events advanced it to `10`; provider-rendered images advanced it through `12`; fork rollback provenance advanced it to `13`; confirmed zero-exclusion fork boundaries advanced it to `14`; asynchronous question reply metadata advanced it to `15`; compaction correlation across `thread_settings_applied` advanced it to `16`; authored local-image locator correction advanced it to `17`; authoritative tool-result image attribution advanced it to `18`; paginated lineage cursors advanced it to `19`; detached abandoned-task checkpoint state advanced it to `20`; current-carrier checkpoint-window replay advanced it to `21`; stable provider record refs advanced it to `22`; whitespace-surrounded asynchronous reply classification advanced it to `23`; bounded accepted-prefix asynchronous reply proof reuse advanced it to `24`; final-response evidence and completion status advanced it to `25`. [Completed file changes](#codex-completed-file-changes) use version `26` for paginated items and `29` for legacy receipts. [Asynchronous assistant delivery](#codex-asynchronous-assistant-delivery) uses `27` for legacy events and `28` for paginated items. Older cursors fall back to a complete snapshot so retained prefixes normalized under an earlier contract are repaired rather than reused.
- Codex `--dump-session` classifies complete legacy file and note wrappers and current `# Files pasted by the user:` wrappers. Preserve raw input for exact pairing, keep the authored body and sibling images, and omit the quoted paste preview. Each note carries `sourcePathSha256` over the UTF-8 absolute path with backslashes converted to slashes. The base never reads the external file. Cursor 30 and native prompt semantics revision 4 invalidate older results. The [ccmsg prompt attachment contract](../../My%20Tools/My%20Commit%20Message%20Generator/docs/workflows/prompt-attachments.md#codex-prompt-wrappers) owns the wrapper grammar and separate explicit local reads.
- **Shared argv helper**: `src-tauri/src/cli_args.rs::extract_flag_value` is the canonical `--flag=value` / `--flag value` parser used by both the desktop and `webui-server` code paths.

- Codex paginated cursors may attach an optional compressed-ancestor prefix proof without changing cursor version 24 or normalized output. Hash the decoder's actual input and any remaining stored bytes through the same reader, bind that whole-file identity to the accepted decoded length/digest, and retain before/after source checks. Exact stored-byte equality then avoids decompression; missing or changed proofs still require decoded-prefix verification, including post-cutoff framing changes. Return learned proofs on unchanged results and omit optional proofs if their addition exceeds the 64 KiB token budget. Preserve compressed-current and supplemental-history behavior. Use the shared bounded BLAKE3 helper for large lineage proofs, listing checkpoints and accepted current-file prefixes during snapshot replay. Hash the old replay tail and newly accepted tail from the parser’s owned copy. Growth confirmation must rehash the accepted prefix from the newly opened file. See the [current-file F5 measurements](../../My%20Tools/My%20Commit%20Message%20Generator/docs/investigations/append-aware-session-refresh.md#current-file-verification-on-changed-f5-2026-12-08). The owning evidence and compatibility boundaries are in the [compressed-ancestor refresh follow-up](../../My%20Tools/My%20Commit%20Message%20Generator/docs/investigations/append-aware-session-refresh.md#compressed-ancestor-verification-follow-up--2026-10-19).

- Codex snapshots in 1.38.2 can return the preceding completed-task checkpoint when the final task is small relative to the history, so clients reopening a saved transcript can replay its final turn. The earlier boundary must lie in the current carrier, have no detached lanes, and reproduce the same normalized tail through a bounded independent replay, including the accepted asynchronous reply proofs. When the proof or its budget fails, keep the latest checkpoint. Both choices use the existing opaque cursor and the same full-prefix verification. The [Terminal Live F5 investigation](../../My%20Tools/My%20Commit%20Message%20Generator/docs/investigations/append-aware-session-refresh.md#refresh-after-reopening-and-related-full-reads-2026-12-08) records the limits and the measured effect.

## Important Patterns

- Tauri commands are async and return `Result<T, String>`
- Frontend uses `@tauri-apps/api/core` for invoking backend commands
- All file paths must be absolute when passed to Rust commands
- The app uses Tailwind CSS with custom Claude brand colors defined in `tailwind.config.js`
- Message components are memoized for performance
- AutoSizer is used for responsive virtual scrolling
- Message height is dynamically calculated and cached for variable height scrolling

## Claude Directory Structure Analysis

### Directory Structure

```text
~/.claude/
├── projects/          # Contains project-specific conversation data
│   └── [project-name]/
│       └── *.jsonl    # JSONL files with conversation messages
├── ide/              # IDE-related data
├── statsig/          # Statistics/analytics data
└── todos/            # Todo list data
```

### JSONL Message Format

Each JSONL file contains one JSON object per line. The actual structure differs from what the frontend expects:

#### Raw Message Structure (in JSONL files)

This is the corrected structure based on analysis of the `.jsonl` files.

```json
{
  "uuid": "unique-message-id",
  "parentUuid": "uuid-of-parent-message",
  "sessionId": "session-uuid",
  "timestamp": "2025-06-26T11:45:51.979Z",
  "type": "user | assistant | system | summary",
  "isSidechain": false,
  "cwd": "/path/to/working/directory",
  "version": "1.0.35",
  "requestId": "request-id-from-assistant",
  "userType": "external",
  "message": {
    "role": "user | assistant",
    "content": "..." | [],
    "id": "msg_...",
    "model": "claude-opus-4-20250514",
    "stop_reason": "tool_use",
    "usage": { "input_tokens": 123, "output_tokens": 456 }
  },
  "toolUse": {},
  "toolUseResult": "..." | {}
}
```

**Note:** The fields `parentUuid`, `isSidechain`, `cwd`, `version`, `requestId`, `userType`, `toolUse`, `toolUseResult` are optional. The fields `id`, `model`, `stop_reason`, `usage` are specific to assistant messages and are also optional.

### Content Types

#### 1. User Message Content Types

**Simple String Content**

```json
{
  "type": "user",
  "message": {
    "role": "user",
    "content": "더 고도화할 부분은 없을까?"
  }
}
```

**Array Content with tool_result**

```json
{
  "type": "user",
  "message": {
    "role": "user",
    "content": [
      {
        "tool_use_id": "toolu_01VDVUHPae8mbcpER7tbbHvd",
        "type": "tool_result",
        "content": "file content here..."
      }
    ]
  }
}
```

**Array Content with text type**

```json
{
  "type": "user",
  "message": {
    "role": "user",
    "content": [
      {
        "type": "text",
        "text": "Please analyze this codebase..."
      }
    ]
  }
}
```

**Command Messages**

```json
{
  "type": "user",
  "message": {
    "role": "user",
    "content": "<command-message>init is analyzing your codebase…</command-message>\n<command-name>/init</command-name>"
  }
}
```

#### 2. Assistant Message Content Types

**Text Content**

```json
{
  "type": "assistant",
  "message": {
    "role": "assistant",
    "content": [
      {
        "type": "text",
        "text": "I'll help you fix these Rust compilation errors..."
      }
    ]
  }
}
```

**Tool Use Content**

```json
{
  "type": "assistant",
  "message": {
    "role": "assistant",
    "content": [
      {
        "type": "tool_use",
        "id": "toolu_01QUa384MpVwU4F8tuF8hg9T",
        "name": "TodoWrite",
        "input": {
          "todos": [...]
        }
      }
    ]
  }
}
```

**Thinking Content**

```json
{
  "type": "assistant",
  "message": {
    "role": "assistant",
    "content": [
      {
        "type": "thinking",
        "thinking": "사용자가 메시지 객체의 내용이 null이고...",
        "signature": "EpUICkYIBRgCKkCB6bsN5FuO+M1gLbr..."
      }
    ]
  }
}
```

#### 3. Tool Use Result Structures

**File Read Results**

```json
{
  "toolUseResult": {
    "type": "text",
    "file": {
      "filePath": "/Users/jack/client/ai-code-tracker/package.json",
      "content": "{\n  \"name\": \"ai-code-tracker\"...",
      "numLines": 59,
      "startLine": 1,
      "totalLines": 59
    }
  }
}
```

**Command Execution Results**

```json
{
  "toolUseResult": {
    "stdout": "> ai-code-tracker@0.6.0 lint\n> eslint src --fix",
    "stderr": "",
    "interrupted": false,
    "isImage": false
  }
}
```

**Error Results**

```json
{
  "message": {
    "content": [
      {
        "type": "tool_result",
        "content": "Error: The service was stopped\n    at ...",
        "is_error": true,
        "tool_use_id": "toolu_01PKwT3i8u1ryjWZpMBWmDjX"
      }
    ]
  }
}
```

**Todo List Results**

```json
{
  "toolUseResult": {
    "oldTodos": [...],
    "newTodos": [...]
  }
}
```

**Multi-Edit Results**

```json
{
  "toolUseResult": {
    "filePath": "/Users/jack/client/ai-code-tracker/src/extension.ts",
    "edits": [
      {
        "old_string": "...",
        "new_string": "...",
        "replace_all": false
      }
    ],
    "originalFileContents": "..."
  }
}
```

#### 4. Special Message Types

**Summary Messages**

```json
{
  "type": "summary",
  "summary": "AI Code Tracker: Comprehensive VS Code Extension Analysis",
  "leafUuid": "28f1d1f6-3485-48a6-9408-723624bc1e42"
}
```

### Message Metadata Fields

- `parentUuid`: Links to parent message in conversation tree
- `isSidechain`: Boolean indicating if this is a sidechain conversation
- `userType`: Usually "external" for user messages
- `cwd`: Current working directory when message was sent
- `sessionId`: Unique session identifier
- `version`: Claude client version
- `timestamp`: ISO 8601 timestamp
- `uuid`: Unique message identifier
- `requestId`: Present in assistant messages

### Content Rendering Status

Currently Supported:

- ✅ Text content (`type: "text"`) - with citations support
- ✅ Tool use (`type: "tool_use"`)
- ✅ Tool results (`type: "tool_result"`)
- ✅ Command messages (within text content)
- ✅ Thinking content (`type: "thinking"`)
- ✅ Redacted thinking (`type: "redacted_thinking"`) - encrypted by safety systems
- ✅ Image content (`type: "image"`) - base64 and URL sources
- ✅ Server tool use (`type: "server_tool_use"`) - e.g., web_search
- ✅ Web search results (`type: "web_search_tool_result"`)
- ✅ Document content (`type: "document"`) - PDF and plain text
- ✅ Search results (`type: "search_result"`)
- ✅ MCP tool use (`type: "mcp_tool_use"`) - Model Context Protocol tool calls
- ✅ MCP tool result (`type: "mcp_tool_result"`) - MCP tool execution results
- ✅ Citations - inline source references

2025 Beta Content Types:
- ✅ Web fetch result (`type: "web_fetch_tool_result"`) - Full page/PDF content retrieval (beta: web-fetch-2025-09-10)
- ✅ Code execution result (`type: "code_execution_tool_result"`) - Legacy Python execution (beta: code-execution-2025-08-25)
- ✅ Bash execution result (`type: "bash_code_execution_tool_result"`) - Bash command execution (beta: code-execution-2025-08-25)
- ✅ Text editor result (`type: "text_editor_code_execution_tool_result"`) - File operations (beta: code-execution-2025-08-25)
- ✅ Tool search result (`type: "tool_search_tool_result"`) - MCP tool discovery (beta: mcp-client-2025-11-20)

Message-level Metadata (2025):
- ✅ `costUSD` - API usage cost
- ✅ `durationMs` - Response latency

### Recent Updates

- **2025 Beta Content Types Support (January 2026)**:
  - Added 5 new beta content type renderers:
    - `WebFetchToolResultRenderer` - Web page/PDF content retrieval
    - `CodeExecutionToolResultRenderer` - Legacy Python code execution
    - `BashCodeExecutionToolResultRenderer` - Bash command execution
    - `TextEditorCodeExecutionToolResultRenderer` - File view/create/edit/delete operations
    - `ToolSearchToolResultRenderer` - MCP tool discovery results
  - Added shared `safeStringify` utility in `src/utils/jsonUtils.ts`
  - Memoized `ClaudeContentArrayRenderer` for performance
- **2025 Content Types Support (December 2025)**:
  - Added support for new content types from Claude API 2025 updates
  - Implemented `redacted_thinking`, `server_tool_use`, `web_search_tool_result`, `document`, `search_result` renderers
  - Added `CitationRenderer` for inline source references
  - Added `costUSD` and `durationMs` fields to message metadata
  - Enhanced `AssistantMessageDetails` to display cost and duration metrics
- **Data Structure & Type Correction (June 2025)**:
  - Performed a deep analysis of `.jsonl` log files in the `~/.claude` directory to verify the exact data structure.
  - Added a `Raw Message Structure` section to this document to accurately model the nested `message` object and include assistant-specific metadata (`id`, `model`, `stop_reason`, `usage`).
  - Updated the corresponding Rust structs in `src-tauri/src/commands.rs` and TypeScript interfaces in `src/types/index.ts` to align with the true data format, enhancing type safety and preventing data loss during parsing.
- **Virtual Scrolling Implementation**: Added react-window with VariableSizeList for efficient rendering of large message lists
- **Performance Optimizations**:
  - Messages are memoized to prevent unnecessary re-renders
  - Dynamic height calculation for variable content sizes
  - AutoSizer for responsive viewport handling
  - Infinite scroll with react-window-infinite-loader
- **Type System Updates**:
  - Fixed ContentItem[] type support in ClaudeMessage interface
  - Added proper TypeScript types for virtual scrolling components
  - Updated messageAdapter to use type-only imports

### Dependencies Added

- `react-window` - Virtual scrolling for performance
- `react-window-infinite-loader` - Infinite scroll support
- `react-virtualized-auto-sizer` - Responsive height calculation
- `@types/react-window` - TypeScript definitions
- `@types/react-window-infinite-loader` - TypeScript definitions

### Known Issues

- The frontend expects content at the root level, but it's actually nested under `message.content`
- Thinking content appears both as a separate type and as tags within text
- Image support is defined in the data structure but not implemented in the UI
- ESLint configuration uses deprecated .eslintignore (migrated to ignores in config)

## Code Quality Checklist (PR #78 리뷰 기반)

코드 작성 시 아래 항목을 반드시 준수한다. 이 체크리스트는 PR #78에서 반복 발견된 34건의 리뷰 이슈를 예방하기 위한 것이다.

### 보안
- 사용자 입력 ID를 파일 경로에 사용할 때 → `^[A-Za-z0-9_-]+$` 검증 필수
- 파일 쓰기 → temp 파일 + rename 패턴(원자적 쓰기)
- Rust에서 디렉토리 순회 시 symlink 차단

### 에러 처리
- 모든 `async/await` → try/catch + 사용자에게 보이는 피드백 (toast/alert). `console.error`만은 부족
- 다단계 저장 → 모든 파싱/검증을 먼저 완료한 후 적용
- 필수 매개변수(`projectPath` 등) → 함수 시작부에 가드 배치

### i18n
- 새 키 추가 → 5개 locale 파일(en, ko, ja, zh-CN, zh-TW) 모두 동시 업데이트
- JSON 중복 키 절대 금지 — `pnpm run i18n:validate`로 검증
- TSX 내 사용자에게 보이는 문자열 → 반드시 `t()` 래핑

### 접근성 (a11y)
- 아이콘 전용 버튼 → `aria-label` 필수
- Dialog → `DialogTitle` 또는 `aria-label` 필수
- `Label`-`Input` 쌍 → `htmlFor`/`id` 연결, ID는 `React.useId()`
- `TooltipTrigger` → 포커스 가능한 요소(`<button>`)로 감싸기

### React 상태 관리
- `setState` 직후 해당 상태를 읽지 말 것 → 값을 인자로 직접 전달하거나 `useEffect` 사용
- 커스텀 훅 내부에서 다른 커스텀 훅 호출 → 인스턴스 분리 문제 주의

### 크로스 플랫폼
- 경로 split → `split(/[\\/]/)` (Windows `\` 대응)
- Rust `fs::rename` → Windows에서 대상 존재 시 실패, `remove_file` 후 rename
- 홈 디렉토리 감지 → `C:\Users\` 패턴 포함

### 기타
- 유틸리티 함수 작성 전 → 기존 utils에 동일 기능 있는지 확인
- null 체크 → `!= null`(loose equality)로 null+undefined 동시 처리
- `localStorage` 접근 → 항상 try/catch

<!-- harness-kit:start — generated by /harness-kit:introspect; re-run replaces this block -->
## Engineering harness

Generated by `harness-kit:introspect`. Generic engineering agents, skills, and
hooks come from the installed **harness-kit** plugin; do not duplicate them here.
Stack, entry points, and release commands are documented above in this file —
this block adds only the discipline spine and agent/critic routing.

### 0. Top-level rules

- **0.0 Establish before executing.** On a multi-step task, restate the original
  ask + your plan before the first tool call. Self-check: ① ambiguity ② scope
  ③ is this the real problem. A failing core → stop and confirm.
- **0.1 Skill first, then delegate.** If a skill matches the request, invoke it
  before editing / Bash / git. For architecture work delegate to the matching
  agent in Agents below; for verification delegate to the matching critic.
- **0.2 Verify before claiming.** Data and state claims = a real query or grep,
  never inferred from code. Repo / PR state = real `gh` / `git`, never assumed.
- **0.3 No premature "done".** Done requires a real end-to-end run with real
  input / output and the evidence shown (command + output / test result).
  Run the `change-verifier` agent before reporting done.
- **0.4 Commit gate.** Before commit: tests pass + typecheck / lint + a single
  logical unit. Fix hook failures at the root, never `--no-verify`.
- **0.5 Scope lock.** On a negative constraint ("only X", "not Y"),
  re-acknowledge it and stop before exceeding it.
- **0.6 No overclaim.** Before a terminal / analytical claim — "limit",
  "impossible", "sufficient", "complete", "no effect" — self-gate: can a
  measurement or check falsify this? If it's cheap and unrun, run it first.
  For a high-stakes conclusion the user will act on, delegate to `claim-checker`.

### Test discipline

- Frontend: `vitest` — one-shot run `pnpm exec vitest run`. Typecheck with
  `pnpm tsc --build .` (same as CI).
- Backend: `pnpm test:rust` from the root is MANDATORY for the serial `cargo test -- --test-threads=1` gate with isolated integration compilation. Profile state is thread-local and fails closed without a guard; serial libtest remains required for other process-global test state. Windows KnownFolder lookup ignores ambient HOME/USERPROFILE. See Rust test profile safety above. Lint `cargo clippy --all-targets --all-features -- -D warnings` for native-build coverage and `pnpm test:rust clippy` for isolated-build coverage; format `cargo fmt --all -- --check` in `src-tauri/`.
- Tests-first for non-trivial changes; for backend / library code (Rust
  providers, parsers, commands) a failing test comes before the implementation.
- i18n changes: `pnpm run i18n:validate` is part of the gate.

### Workflow

- **Specs.** Non-trivial work (≥2 modules / ≥3 commits / a new ADR) starts with
  `/harness-kit:new-spec <name>` → `specs/<date>-<name>/{spec,plan,context}.md`.
  Skip for small work (single file, doc-only, follow-up).
- **Decisions.** Record a non-obvious or hard-to-reverse decision as an ADR:
  `/harness-kit:adr <title>` → `docs/adr/NNNN-*.md`.
- **Scratch.** Temp / working files go in the gitignored `scratch/`, never the
  repo root.
- **Resume.** Stopping mid-task → `/harness-kit:handoff`; a fresh session
  continues with `/harness-kit:pickup`.
- **Build.** A non-trivial behavior change → `/harness-kit:tdd` (red → green →
  refactor) or delegate to `tdd-runner`. A hard bug / regression →
  `/harness-kit:diagnose`.

### Agents — the main agent delegates here automatically

- `typescript-architect` — structural / refactoring / deepening architecture
  work in the React frontend (`src/`).
- `rust-architect` — structural / refactoring / deepening architecture work in
  the Tauri backend (`src-tauri/`).

(Repo-specific agents — `external-pr-reviewer`, `provider-pr-specialist`,
`issue-analyzer`, `i18n-completeness-checker`, `tauri-axum-parity-checker`,
`release-gate-runner` — predate the harness and keep their own routing rules.)

### Critics — independent checks, routed on demand by your phrasing

The harness-kit plugin ships these read-only critics; delegate when the request
matches. On demand, NOT by default.

- `instruction-critic` — is this the right ask? — before non-trivial work.
- `requirement-fidelity-critic` — does the spec still match the original ask? — after a spec.
- `change-verifier` — is the change actually complete? — before "done".
- `claim-checker` — is a terminal claim measured or asserted? — before "limit / sufficient / fully-solves".
- `spec-reviewer` — did the PR deliver its spec's scope? — at PR time (no-ops if no spec).
- `readability-critic` — can a human decide from this output? — before shipping a human-facing surface.
- `pr-shepherd` — is the PR mergeable? — after opening / updating a PR.
- `architecture-reviewer` — is a structural change sound? — after a refactor.
- `ui-verify` — does the UI actually render and work? — after a frontend change
  (pairs with the existing visual-verification practice: WebUI `--serve
  --no-auth` + Playwright).

### Architecture

- Two generated architects: `typescript-architect` (root frontend) and
  `rust-architect` (moved from the `src-tauri` member render to
  `.claude/agents/` so it loads at the repo root).
- Sub-context map: `src-tauri/CLAUDE.md` holds backend-specific rules and wins
  on conflict for work inside `src-tauri/`.
- Data stores (SQLite `state.vscdb`, provider session DBs) are READ targets of
  the app, not an app-owned data layer — verify data claims per §0.2 with real
  queries against sample files, not inference.
<!-- harness-kit:end -->
