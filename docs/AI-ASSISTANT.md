# AI Assistant Architecture & Implementation Guide

This document describes Rustudio's upgraded multi-protocol AI assistant system, Xingchi (`gpt-6.1-sol`) Responses API support, context compaction engine, official OpenAI OAuth / Anthropic compliance model, OS credential security, mobile/Play UI integration, and codebase reuse traceability against [`shplash/minis-open`](https://github.com/shplash/minis-open).

---

## 1. Architecture Overview

The AI assistant lives primarily under `src/assistant/`, sharing Rustudio's native project-aware Roblox tools (`src/assistant/tools.rs`, DataModel inspection, Luau editing, scripts search, Play control, screenshots, Creator Store, Team Create, and MCP tools) across every protocol and provider:

| Module | Responsibility |
| --- | --- |
| `src/assistant/providers.rs` | Provider registry schema v2 (`CustomProviderConfig`, `ModelConfig`, `ApiProtocol`, `AuthMethod`), built-ins, `preset_xingchi()`, `/models` discovery parser & manual merge |
| `src/assistant/responses.rs` | First-class OpenAI Responses API serializer, dual-ID tool pairing (`call_id` + `fc_id`), prompt cache key derivation, SSE stream decoder (`ResponsesSseDecoder`), `ResponsesFunctionCallAssembler`, `ReasoningEcho`, non-streaming parser |
| `src/assistant/thinking.rs` | Capability catalog per provider/model (`ThinkingLevel`, `ThinkingCapabilities`), capability clamping/resolution (`resolve_thinking_level`), protocol-specific parameter emission |
| `src/assistant/compaction.rs` | Tiered `ContextPolicy`, calibrated token estimation (`ModelCalibration`), bounded recent-turn retention (`walk_back_user_turns_bounded`), `trim_outbound_messages`, `CompactMarker`, overflow & segment retry detection |
| `src/assistant/oauth.rs` | Official OpenAI "Sign in with ChatGPT" (SIWC) OAuth 2.0 + PKCE (`https://auth.openai.com`), JWKS RSA/ECDSA verification (`ring`), scope check (`chatgpt.tokens.use.direct`), token refresh & revocation, Anthropic third-party OAuth compliance status |
| `src/assistant/secrets.rs` | Cross-platform OS secret slots (`ios_keychain` / `keyring` / `0o600` local fallback / wasm memory-only OAuth), secret redaction (`redact_secrets`), base URL & header validation, host credential matching |
| `src/assistant/appearance.rs` | Persisted `AssistantAppearanceConfig` (panel position, width, glass opacity, font scale, density, spacing, thinking/tool folding defaults, `keep_open_during_play`) |
| `src/assistant/byok.rs` | Schema v1 → v2 config loading & secret migration, `prepare_request_for_provider`, `stream_turn_native_v2`, `stream_turn_web_v2`, model discovery requests |
| `src/assistant/mod.rs` | Agent loop integration, `/compact [focus]`, automatic/manual/point compaction orchestrators, rollback/revert, recursive chunk summarization + extractive fallback |
| `src/assistant/hub_ui.rs` | Unified 5-tab `AI Hub` (`Model`, `Providers`, `Accounts`, `Context`, `Appearance`) shared by Home screen & Editor |
| `src/assistant/ui.rs` | Chat thread rendering, model picker with billing badges, capability-gated Thinking pill, compact progress/incomplete banners, inline `CompactMarker` dividers + summary modal |
| `src/mobile_ui.rs` & `src/app.rs` | Appearance-driven mobile drawer sizing/position/alpha, Play-session persistent Assistant overlay & sparkles toggle, desktop fullscreen Play overlay |
| `src/start_page.rs` & `src/start_page/mobile.rs` | Dedicated Home screen AI section (`MobileTab::Ai` on phone portrait/landscape + `AI Assistant` nav view on desktop Home) |

All existing Roblox AI (`AssistantProvider::Roblox`), native Anthropic/OpenAI/Gemini providers, agent tools, safety confirmations, and MCP tools continue working without degradation.

---

## 2. OpenAI Responses API & Xingchi Compatibility

### Root Cause of Legacy 404 Errors
Previously, Rustudio routed all OpenAI-compatible providers through `/v1/chat/completions`. Providers exposing only the OpenAI Responses API returned `404 Not Found` on generation even when `/v1/models` succeeded or manual configuration was supplied.

### First-Class Responses Implementation (`src/assistant/responses.rs`)
- **Request schema (`build_responses_request`)**: Emits `model`, `instructions`, typed `input` items (`message`, `function_call`, `function_call_output`, plus preserved `ReasoningEchoItem`s), Responses-format `tools` (`type: "function"`, flat `name`/`description`/`parameters`), `max_output_tokens`, `stream: true`, `prompt_cache_key`, and validated `reasoning` object without invalid Chat Completions parameters.
- **Tool call & ID hygiene**: Encodes and restores `(call_id, fc_id)` pairs via `encode_dual_id` / `split_dual_id`, capping IDs to `MAX_RESPONSES_ID_LEN = 64` and synthesizing `fc_...` prefixes via `sanitize_fc_id` so multi-turn agent tool chains stay valid across providers.
- **SSE & non-streaming parsing (`ResponsesSseDecoder`)**: Handles `response.output_text.delta`, `response.reasoning_summary_text.delta`, `response.reasoning_text.delta`, `response.output_item.added`, `response.function_call_arguments.delta`, `response.function_call_arguments.done`, `response.output_item.done`, `response.completed`, `response.incomplete`, and `response.failed`, alongside usage accounting (`input_tokens`, `output_tokens`, `cached_input_tokens`, `reasoning_tokens`).

### Xingchi Preset Configuration
Available directly via **AI Hub -> Providers -> + Add Xingchi Preset** (`providers::preset_xingchi`):
- **Provider Name**: `Xingchi` (`Xingchi (GPT-6.1 Sol)`)
- **Base URL**: `https://api.xingchiapi.com` (`append_v1: true` -> resolves to `https://api.xingchiapi.com/v1/responses`)
- **Protocol**: `ApiProtocol::OpenAiResponses`
- **Model ID**: `gpt-6.1-sol`
- **Context Window**: `1,050,000` tokens
- **Max Output**: `128,000` tokens
- **Reasoning**: Enabled with supported levels `low`, `medium`, `high`, `xhigh`, `max`
- **Parameter safety**: Never sends `none`, `minimal`, `temperature`, or `top_p` to `gpt-6.1-sol` (verified in `thinking::catalog_for_model` & `resolve_thinking_level`)
- **API Key**: Never hardcoded or stored in JSON config; configured by the user into OS credential storage (`provider:xingchi`).

---

## 3. Thinking & Reasoning Controls

- `ThinkingLevel`: `Off`, `Minimal`, `Low`, `Medium`, `High`, `XHigh`, `Max`.
- **Capability gating (`src/assistant/thinking.rs`)**: Each `(protocol, base_url, model_id, supports_reasoning, model_efforts)` resolves a `ThinkingCapabilities` struct before UI rendering and again before wire serialization.
  - Only levels in `caps.supported` appear in the composer pill and AI Hub model selector.
  - Unsupported requests (e.g. `Off` or `Minimal` on `gpt-6.1-sol`) resolve cleanly via `resolve_thinking_level` to the nearest valid level (`Low` for `gpt-6.1-sol`), or `None` for non-reasoning models (`gpt-4o`, etc.).
  - Protocol emitters (`apply_openai_responses_thinking`, `apply_openai_chat_thinking`, `apply_anthropic_thinking`, `apply_gemini_thinking`) ensure unsupported fields (such as `temperature` when reasoning is active on reasoning-strict models) are stripped rather than triggering 400 errors.
- Supports both persistent default preference and per-session override (`assistant.thinking_level_override`).

---

## 4. Context Management & Compaction

Ported and adapted from OpenMinis's compaction state machine into `src/assistant/compaction.rs` and `src/assistant/mod.rs`:

- **Calibrated context tracking**: Combines actual reported provider input token usage with `ModelCalibration` EMA ratios over `estimate_wire_tokens` / `estimate_api_messages_tokens`.
- **Thresholds & practical window caps**: `ContextPolicy::for_window` adapts offload/compact headroom (`>= 128k`, `64k..128k`, `32k..64k`, `< 32k`) and respects user-configured `practical_window_cap` (important when endpoints enforce a smaller effective limit than an advertised 1,050,000-token window).
- **Safe recent-turn retention (`walk_back_user_turns_bounded`)**: Preserves the newest real user turns (`DEFAULT_KEEP_RECENT_USER_TURNS = 3`) and keeps tool-use / tool-result pairs intact when trimming or compacting.
- **Automatic, manual & point compaction**:
  - Automatic compaction triggers cleanly when pre-send or in-loop usage crosses configured thresholds, or after a context overflow error (`assistant_try_handle_overflow_error`).
  - Manual compaction via `/compact [optional focus]`, header overflow menu, AI Hub **Context** tab, or per-message **"Compact here"** action (`assistant_compact_before_msg`).
- **Resilience & Rollback**: Supports cancellation (`assistant_cancel_compaction`), multi-chunk recursive summarization for oversized histories, deterministic `build_local_extractive_summary` fallback if summarization fails, non-destructive `CompactMarker` history dividers (inspect summary modal + one-tap **Revert** via `assistant_revert_last_compact`), and anti-loop guards.

---

## 5. Authentication Security & Compliance (OpenAI & Anthropic)

### OpenAI ("Sign in with ChatGPT" / SIWC) — `src/assistant/oauth.rs`
- Implements **official OpenAI Sign in with ChatGPT (SIWC)** OAuth 2.0 + PKCE (`S256`) using OIDC discovery at `https://auth.openai.com/.well-known/openid-configuration`.
- Enforces `127.0.0.1` loopback redirect validation (`validate_loopback_redirect_uri`), cryptographic `state` & `nonce` validation (`validate_callback_request`), ID-token signature verification against OpenAI JWKS (`RS256` / `ES256` via `ring::signature`), and mandatory scope check for `chatgpt.tokens.use.direct`.
- Supports system browser flow (`SFSafariViewController` via `rustudio_ios_open_auth_session` on iOS; OS browser + loopback listener on desktop), automatic access-token refresh (`refresh_openai_session_with_discovery`), OAuth token revocation + sign-out (`sign_out_openai`), and strict separation from API keys (`oauth_provider_never_falls_back_to_api_key`).
- **Explicit architectural boundary**: Rustudio intentionally did **not** port OpenMinis's `CodexOAuthManager.swift` / unofficial `chatgpt.com/backend-api/codex/responses` (`codex_cli_rs` impersonation) flow.

### Anthropic (Claude) — Legal & Terms Compliance
- Consumer `claude.ai` OAuth tokens are restricted to first-party Anthropic products and prohibited for third-party applications per Anthropic's Legal & Compliance documentation (`https://code.claude.com/docs/en/legal-and-compliance`).
- Rustudio exposes `AnthropicAuthStatus::current()` and refuses consumer OAuth workarounds (`attempt_consumer_oauth` returns a structured policy error).
- Anthropic models integrate cleanly via official Anthropic Console API Keys (`x-api-key`), clearly labeled `"API Key Billing"` in the model picker, provider list, and Accounts tab.

---

## 6. Credential Storage, Privacy & Migration

- **Zero secrets in JSON config**: `~/.config/rustudio/assistant_byok.json` uses schema v2 and stores only non-sensitive metadata (`providers`, `models`, `thinking`, `compaction`, `custom_headers` excluding auth). Legacy v1 secret fields (`anthropic_api_key`, `openai_api_key`, `gemini_api_key`) are marked `#[serde(skip_serializing)]`.
- **Automatic v1 -> v2 migration**: `ByokConfig::migrate_and_normalize` moves any legacy plaintext keys into OS secret storage on first load and immediately rewrites `assistant_byok.json` without secret values.
- **Platform secret backends (`crates/rustudio-account/src/store.rs`, `src/assistant/secrets.rs`)**:
  - **iOS**: Native `ios_keychain` (with automatic migration of legacy file secrets into Keychain).
  - **Desktop (macOS / Linux / Windows)**: `keyring` crate (Keychain / Secret Service / Credential Manager) with restricted `0o600` local fallback only when no system keyring daemon exists.
  - **Web (`wasm32`)**: OAuth sessions (`assistant-oauth-*`) stay strictly in memory (`WEB_MEM_SECRETS`, never `localStorage`).
- **Leak prevention**: `secrets::redact_secrets`, `validate_base_url` (HTTPS required except loopback), `validate_custom_headers` (rejects CRLF injection and reserved `Host`/`Content-Length` overrides), and `credential_host_matches` prevent keys or tokens from appearing in error banners/logs or crossing unintended hosts.

---

## 7. Mobile Usability, Play Persistence & Home AI Section

- **Touch-first AI Hub (`src/assistant/hub_ui.rs`)**: Shared between Home screen (`MobileTab::Ai` on portrait top bar / landscape navigation rail + `"AI Assistant"` entry on desktop Home in `src/start_page.rs`) and in-editor gear menu. Uses `>= 36dp` mobile hit targets, clear billing badges (`Roblox Quota`, `API Key Billing`, `ChatGPT Subscription`), and zero nested `ScrollArea`s.
- **Appearance Customization (`src/assistant/appearance.rs`)**: Configurable layout mode (`Compact` / `Standard` / `Expanded`), panel side (`Left` / `Right` / `Bottom`), landscape width fraction, glass surface opacity slider, typography scale (`Small` / `Normal` / `Large` / `XLarge`), message density (`Compact` / `Comfortable` / `Spacious`), spacing slider, auto-expand thinking, consecutive tool folding, and `keep_open_during_play`.
- **Persistent Play Panel (`src/mobile_ui.rs`, `src/app.rs`)**: When `keep_open_during_play` is enabled, `MobileDrawer::Assistant` stays open across Play entry/exit, exposes a sparkles toggle button right inside the Play top pill, respects custom panel position/width/height/alpha, and leaves outside touch/camera/thumbstick areas unobstructed. In desktop `fullscreen_frame`, renders as a non-blocking overlay that captures keyboard input only while a chat text field has focus (`ctx.egui_wants_keyboard_input()`). Default disabled preserves exact original Play behavior.

---

## 8. OpenMinis Reuse Accountability Table

| Feature | OpenMinis Reference (`shplash/minis-open`) | Reuse Approach | Rustudio Implementation Status |
| --- | --- | --- | --- |
| **Automatic compaction** | `src/ios/Agent/Chat/AIChatViewModel+Compaction.swift`, `src/ios/Agent/Chat/ContextPolicy.swift`, `src/ios/Agent/Chat/AIChatViewModel+ContextUsage.swift` | **Ported / Adapted** (`ContextPolicy` tiers, calibrated estimation, pre-send & in-loop checks, chunk summarization + extractive fallback, overflow trigger, anti-loop protection) | Implemented & unit-tested in `src/assistant/compaction.rs` & `src/assistant/mod.rs` |
| **Manual compaction** | `src/ios/Agent/Chat/AIChatViewModel+Compaction.swift`, `src/ios/Agent/Chat/AIChatViewModel+SlashCommands.swift`, `src/ios/Agent/Chat/ChatStore+CompactMarkers.swift` | **Ported / Adapted** (`/compact [focus]`, UI triggers, point compaction from a message, `CompactMarker` dividers, view summary modal, revert/rollback, cancellation) | Implemented & unit-tested in `src/assistant/{compaction,mod,ui,hub_ui}.rs` |
| **Context management** | `src/ios/Agent/Chat/ContextPolicy.swift`, `src/ios/Agent/Chat/AIChatViewModel+RequestBudget.swift`, `src/ios/Agent/Chat/AIChatViewModel+ContextUsage.swift` | **Ported / Adapted** (`ModelCalibration`, `practical_window_cap`, `walk_back_user_turns_bounded`, `trim_outbound_messages`, `warm_up_drop` preserving tool pairs) | Implemented & unit-tested in `src/assistant/compaction.rs` & `src/assistant/mod.rs` |
| **Thinking controls** | `src/ios/Providers/ThinkingLevelCatalog.swift`, `src/ios/Providers/Thinking/{ThinkingRule,ThinkingRuleResolver,ThinkingWireFormat}.swift`, `src/ios/Agent/Chat/AIChatViewModel+ThinkingLevel.swift` | **Ported / Adapted** (`gpt-6.1-sol` effort rules `low..max`, clamping/resolution, stripping `temperature`/`top_p` on active reasoning, per-session override + default) | Implemented & unit-tested in `src/assistant/{thinking,providers,ui,hub_ui}.rs` |
| **Chat customisation** | `src/ios/Views/Settings/AppearanceSettingsView.swift`, `src/ios/Views/Chat/AIChatView/{AIChatView,AIChatView+ComposerControls,AIChatView+Banners}.swift` | **Adapted + New Rustudio-native** (adopted OpenMinis font scaling, density/spacing, compact/incomplete banners & composer pills; built egui panel width/side/opacity & `hub_ui` appearance controls) | Implemented in `src/assistant/{appearance,hub_ui,ui}.rs` & `src/mobile_ui.rs` |
| **Persistent panel** | `src/ios/Agent/Chat/AlwaysOnController.swift`, `src/ios/Views/Chat/AlwaysOnOverlay.swift` | **Implemented from scratch (Rustudio-native)** — OpenMinis's `AlwaysOn*` is an OLED sleep/screen-saver overlay for standalone iOS chat, not an interactive in-engine Playtest overlay | Implemented & unit-tested in `src/mobile_ui.rs` & `src/app.rs` (`should_preserve_drawer_on_play`, `should_render_play_assistant_overlay`, `fullscreen_frame`) |
| **Provider / model configuration** | `src/ios/Providers/{ProviderInstance,ProviderTypes,ModelEntry,ProviderConfigStore,URLBuilding,OpenAI/OpenAIAgentProvider}.swift` | **Ported / Adapted** (URL `/v1` normalization, multi-protocol dispatch, `/models` discovery + manual `ModelConfig` overrides, schema v1->v2 credential split & migration from `ProviderMigration.swift`) | Implemented & unit-tested in `src/assistant/{providers,responses,secrets,byok,hub_ui}.rs` |
| **Claude & Codex authentication** | `src/ios/Providers/OpenAI/OAuth/CodexOAuthManager.swift`, `src/ios/Providers/Anthropic/OAuth/ClaudeOAuthManager.swift` | **Intentionally NOT ported (security & compliance)** — OpenMinis uses third-party OAuth against private/restricted endpoints (`claude.ai`, Codex CLI client ID); replaced with official OpenAI SIWC PKCE + JWKS (`chatgpt.tokens.use.direct`) and policy-compliant Anthropic API-key flow | Implemented & unit-tested in `src/assistant/oauth.rs` & `src/assistant/hub_ui.rs` |

---

## 9. Verification Summary

- Command results recorded in the final execution verification pass (run after all source & documentation edits):
  - Run on the Linux dev VM:

- `cargo check --workspace --all-targets --locked`: passed.
- `cargo test --lib --locked -- assistant:: ...` plus `cargo test --test ui_glyphs --locked`: after test fixes, all assistant tests passed except one (the redirect-block test), which then passed on its own rerun. `ui_glyphs` passed.
- `python3 tools/web/check-wasm-panics.py`: ok.
- A full `cargo test --workspace --locked` run was started but NOT confirmed before this commit; its result is not recorded here.

Not verified: the `wasm32-unknown-unknown` build (target not installed), the iOS Swift bridge / `ios_ffi` changes (not compiled on Linux), on-device Play overlay behaviour, and live Xingchi / OAuth calls.
