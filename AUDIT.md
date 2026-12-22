# tenby10 Client — Auditor's Guide

**Audience:** any human or AI agent auditing the tenby10 desktop client before trusting it with
OS-level input and screen access.

**Claim under audit:** *"tenby10 is not a keylogger, does not capture anything sensitive, keeps your
raw activity on your machine, and scores your focus by fair, inspectable rules."* When you enroll and
share a link, signed 10-minute *summaries*, your scoring configuration and — once you connect your
own AI — a signed one-or-two-sentence *work note* per day are uploaded to tenby10. Raw keystrokes and
raw window titles are not, and no screen images exist to upload (§2, §3). That work note is prose
your own AI writes *from* your window titles, so it is the one place where title-*derived* text
travels to tenby10; read rows 4 and 9 before you rely on that boundary. The other egress is opt-in
BYOK inference: activity text (window titles included) sent directly to the LLM provider *you*
configure (row 5) — fully on-device with local Ollama. Separately, the desktop app asks GitHub once
a day whether a newer release exists, sending nothing that identifies you or the device (row 11);
one switch turns it off. If you switch on usage counts, and only then, the app also sends tenby10 a
usage report once a day: seven fields about this install, with no identifier, and never your hours, apps
or window titles (row 12). When you press Send in the feedback form, the app sends tenby10 what you
put in the form, with the app's version and operating system, once (row 13).

This guide maps each of those claims to the exact source that proves (or, honestly, does **not** yet
prove) it. Every reference is `file:line` and is meant to be opened and read directly — do not take
this document's word for it. The `## How to verify` section at the bottom gives grep recipes so you
can re-derive every claim yourself.

A reference like "ADR 0018" names a numbered decision record in the project's internal decision log.
Those records say *why* a design choice was made; they are not part of this repository, and are
available on request. Nothing here rests on them — every claim below is proven by the code
references, which are all in this repository.

This client is **source-available** under the PivotalPoint Source-Available License, Version 1.0
(PPSAL-1.0 — see [LICENSE](LICENSE)) — the full client that runs on your machine is readable and
auditable; the cloud portal is not part of this repository.

> **Found a vulnerability while auditing?** Please report it **privately** — see
> [SECURITY.md](SECURITY.md). Don't open a public issue for security problems.

---

## TL;DR verdict table

| # | Claim | Status | Primary evidence |
|---|-------|--------|------------------|
| 1 | No key **content** is captured (not a keylogger) | ✅ Verified in code | [daemon.rs:246](daemon/src/daemon.rs#L246) — `KeyPress(_)` discards the key value |
| 2 | Only counts/metadata are stored per minute | ✅ Verified | [daemon.rs:418](daemon/src/daemon.rs#L418), [db.rs schema](daemon/src/db.rs) |
| 3 | No screen capture exists at all | ✅ Verified | No capture code in the client (ADR 0018) — §3 has the grep and names the two lookalike symbols it deliberately excludes |
| 4 | Raw keystrokes never leave the machine; **raw** window titles never reach tenby10 | ⚠️ Verified, but narrowed on 2026-08-14 | Still true of raw titles: no upload payload has a title field ([sync.rs:85](daemon/src/sync.rs#L85), [sync.rs:168](daemon/src/sync.rs#L168), [sync.rs:185](daemon/src/sync.rs#L185)). What changed: a title-*derived* sentence now does reach tenby10, in the daily work note (§2) — row 9 is what constrains it. Raw titles still go only to your own BYOK provider (row 5) |
| 5 | Cloud sync (when enrolled) is count/category summaries + hashes + config + your daily work notes; your BYOK provider is the only other destination for your data | ✅ Verified, scope corrected | Five endpoints, all inventoried in §2 — [sync.rs](daemon/src/sync.rs). BYOK calls live in [llm.rs](daemon/src/llm.rs), reached from slot scoring, note writing, and debrief writing (`generate_pending_debriefs`, [daemon.rs](daemon/src/daemon.rs)); the debrief's output stays local (§1a) |
| 6 | No image is sent to your LLM provider, ever | ✅ Verified structurally | The provider trait takes text only ([llm.rs](daemon/src/llm.rs)); nothing in the client can produce an image to send |
| 7 | Focus-scoring rules are deterministic and inspectable | ✅ Verified | [evaluator.rs](daemon/src/evaluator.rs), [entropy.rs](daemon/src/entropy.rs) |
| 8 | Local logs are tamper-evident (full-payload hash chain) + self-signed when enrolled | ✅ Verified | [db.rs `insert_slot_summary`/`verify_ledger_integrity`](daemon/src/db.rs) — work notes have their own chain, same construction (§5). Slots recorded before pairing keep a local chain of their own; the shared chain starts at the first signed slot (#180) |
| 9 | Your daily work note names the work in its own words — never a verbatim window title, never a person | ⚠️ Mechanism-enforced for verbatim titles; prompt-steered for the rest | The default prompt ([config.rs:60](daemon/src/config.rs#L60)) instructs the model to name the project, document, or feature in its own words, and to reproduce no window title, file path, or URL verbatim and no person's name (ADR 0019 §4). The verbatim rule does not rest on the model: before a note is signed, `note_quotes_a_title` ([untrusted.rs](daemon/src/untrusted.rs), called from [daemon.rs:594](daemon/src/daemon.rs#L594)) refuses a note that echoes a ≥32-normalized-character run of any title captured that day, and `sanitize_note` ([llm.rs:108](daemon/src/llm.rs#L108)) rejects empty or essay-length replies. Short names (a repo, a product) pass the echo check by design. The person-name rule and the naming instruction remain prompt-steered; the prompt's SHA-256 is bound into the signed record so a reader can check which rules applied |
| 10 | Anyone you share a link with, a client or a manager, sees only what you uploaded: never your screen, window titles, URLs or what you typed | ✅ Bounded by §2; the page itself is rendered by the cloud | §7 lists what the page shows and when new hours appear; commands 3 to 5 in How to verify prove the bound |
| 11 | The update check sends nothing that identifies you or this device, installs nothing, and can be turned off | ✅ Verified | One unauthenticated `GET` of GitHub's public latest-release API, at most once a day, with a fixed `User-Agent` and no query, cookies, device ID or installed version ([update_check.rs](desktop/src-tauri/src/update_check.rs)). The version comparison happens locally; a newer release only shows a banner and a tray item that open the release page. Off when `disable_update_check` is set (Settings → Connect → Check for updates). §2 item 4 |
| 12 | The usage report is off unless you switch it on, and sends seven fields and no identifier | ✅ Verified | One `POST` to the tenby10 cloud's `/api/v1/usage`, at most once a day, only while `share_usage_counts` is true ([usage_report.rs](desktop/src-tauri/src/usage_report.rs)). Off by default; a missing or unreadable setting means off; development builds never send. The body is built in one place (`build_report`): schema, app version, operating system, install week, setup stage, days with activity in the last 7, and whether AI is on. No install ID, account, device ID or key, and never hours, scores, app names, window titles, notes or rules. Locked by `the_body_has_exactly_the_seven_fields`. §2 item 5 |
| 13 | Feedback goes only when you press Send, and carries only what the form shows | ✅ Verified | One `POST` to the tenby10 cloud's `/api/v1/feedback`, made only by the form's Send button ([feedback.rs](desktop/src-tauri/src/feedback.rs)). The body is built in one place (`build_feedback`): schema, app version, operating system, your answer to "What do you use tenby10 for?", your message, and a reply address if you typed one. No install ID, account, device ID or key, and never hours, scores, app names, window titles, notes or rules. Nothing of it is written to disk. Locked by `the_body_has_exactly_the_six_fields`. §2 item 6 |
| — | Secrets stored in OS keychain, and the signing key never reaches the app window | ✅ Verified | [config.rs `save_config`/`load_config`](daemon/src/config.rs) — `private_key` & `llm_api_key` kept in the OS keychain via the `keyring` crate. Since #94 the settings UI is sent a redacted config with no `private_key` and no API key value ([lib.rs](desktop/src-tauri/src/lib.rs)); the API key is write-only and the app runs under a `default-src 'self'` CSP — see G2 |
| — | Local dashboard makes no third-party calls | ✅ Verified | [dashboard.rs](daemon/src/dashboard.rs) — Outfit font embedded as a data URI; no CDN `<link>` |
| — | The installed app opens **no listening port** | ✅ Verified | The dashboard renders in-app over Tauri IPC. The loopback HTTP server is a debug-only escape hatch for the standalone `daemon` binary, off unless `TENBY10_DEBUG_HTTP` is set — [env.rs `debug_http_enabled`](daemon/src/env.rs) |

Bottom line: the core privacy claims — **no keylogging; no screen capture; raw keystrokes never leave
the machine; raw window titles never reach tenby10 or anyone you share a link with** — hold up
against the code. When you enroll and sync, signed 10-minute *summaries* and your scoring
configuration are uploaded to the cloud (§2); raw activity is not. Connect your own AI and one more
thing is uploaded: a one-or-two-sentence *work note* per finished day, written on your machine from
your own window titles and held for 12 hours so you can revise or withdraw it first. So the honest
boundary is "raw titles stay here", not "nothing derived from a title ever travels" — rows 4 and 9
say how far it goes. Opt-in BYOK inference sends activity text (window titles included) directly to
the provider *you* configure — fully on-device with local Ollama.

The gap previously logged here as **G1** (a `send_screenshots` toggle that never sent anything) is
closed: rather than wire it up, the screenshot subsystem was removed outright (ADR 0018). The toggle
is gone, and so is every line of capture code.

---

## 1. Is it a keylogger? (What is captured from the keyboard)

**No key content is ever read.** The global input listener uses `rdev` and matches key events as
`KeyPress(_)` — the underscore **discards** the actual key/character. All it does is `+1` a counter
and record the *timing gap* between presses (for bot detection), never *what* was typed.

- [daemon.rs:246-255](daemon/src/daemon.rs#L246) — `KeyPress(_)` → increment `keystroke_count`, push
  the inter-key interval in ms. The keycode is pattern-matched away.
- [daemon.rs:257-262](daemon/src/daemon.rs#L257) — mouse buttons and scroll are counted the same way
  (counts only).
- [daemon.rs:263-276](daemon/src/daemon.rs#L263) — mouse *movement* stores `(x, y, timestamp)` for
  entropy analysis. This is cursor coordinates, not content.
- A **second, listen-only** tap in [provenance.rs](daemon/src/provenance.rs) — on macOS a
  `CGEventTap` reading only `kCGEventSourceStateID`, on Windows low-level hooks reading only the
  injected-event flag — classifies each event as real-hardware vs. software-injected and counts them.
  It never reads the key value either, and passes every event through unchanged.
- **Windows keeps some input from tenby10.** Typing and clicks in a program that runs as administrator
  never reach these hooks, so those minutes are stored with zero input and no estimate is made. The app
  names the program on its home screen ([hidden_input.rs](daemon/src/hidden_input.rs)). To notice it,
  tenby10 asks Windows which rights the front program has and when input last arrived, not what it was.

An auditor should confirm there is **no** branch anywhere that reads the key value. Grep recipe in
[How to verify](#how-to-verify).

### What a minute log actually contains
Written once per 60s at [daemon.rs:418-427](daemon/src/daemon.rs#L418). Nothing is written while
tracking is paused or the computer is locked, or on a Mac while its display is off
([sys_state.rs](daemon/src/sys_state.rs)):

| Field | Example | Sensitive? |
|-------|---------|-----------|
| `timestamp` | `1782489000` | no |
| `keystroke_count` | `342` | no — a count, not keys |
| `mouse_click_count` | `45` | no |
| `scroll_event_count` | `12` | no |
| `mouse_distance` | `10453.2` | no |
| `active_app_name` | `"Terminal"` | low |
| `active_window_title` | `"vim daemon.rs"` | **yes — plaintext window title** |
| `low_entropy` | `false` | no |

The one genuinely sensitive field is `active_window_title` (it can contain document names, email
subjects, URLs). It is captured via [daemon.rs:197-215](daemon/src/daemon.rs#L197)
(`active-win-pos-rs`) and stored **locally**. The title itself only leaves the machine if you connect
your own AI, and then it goes to *your* provider — for slot scoring, for writing the daily work
note, and for the private daily debrief (§2). It is **never** a field in anything uploaded to
tenby10. What tenby10 does receive is the work note: a sentence written *from* titles, which is a
weaker boundary than "no title ever travels" and is stated as such in rows 4 and 9.

**§1a. The private daily debrief table.** `daily_debriefs` (#113) stores one local-only record per
day: a narrative paragraph written by *your* AI, the day's category arithmetic, and the day's
episode list (spans, apps, titles, states). It is worker-facing by construction: the table has no
hash, no signature and no sync flag, nothing in [sync.rs](daemon/src/sync.rs) reads it, and the
only reader is the dashboard. Rows expire after 30 days unless explicitly kept
(`prune_expired_debriefs`, [db.rs](daemon/src/db.rs)).

---

## 2. What leaves your machine (network egress inventory)

None of your data leaves the machine until you **enroll** and sync, unless you switch on the usage
report (item 5) or send feedback (item 6). The only request made before enrolling is the once-a-day
update check (item 4), which carries no data of yours, and that stays true unless you switch the
usage report on or press Send in the feedback form. The complete list of outbound calls:

1. **tenby10 cloud sync — only when enrolled.** Once you pair a device,
   [sync.rs](daemon/src/sync.rs) uploads to the tenby10 cloud (`cloud_base_url()`,
   [sync.rs:16](daemon/src/sync.rs#L16), default `https://tenby10.pivotalpoint.io`). This is reached
   only when `config.agent_id` is set ([daemon.rs:923](daemon/src/daemon.rs#L923)). **Five** requests
   exist, and nothing else:
   - **Enrollment** (`enroll_with_cloud`, [sync.rs:22](daemon/src/sync.rs#L22), `POST /api/v1/enroll`):
     your pairing token and **public** key. The private key is generated locally and never leaves the
     keychain.
   - **Signed slot summaries** (`slot_payload`, [sync.rs:85](daemon/src/sync.rs#L85),
     `POST /api/v1/slots`): per 10-minute slot — a focus score, active/idle segment counts,
     keystroke/click **counts**, app-category **counts**, a SHA-256 **hash** of the LLM reasoning
     (not the text), the effective-config hash, and the hash-chain link + Ed25519 signature.
   - **Signed daily work notes** (`summary_payload`, [sync.rs:168](daemon/src/sync.rs#L168),
     `POST /api/v1/summaries`, ADR 0019, shipped 2026-08-14): three or four sentences per finished
     local day, **as text**. This is the only upload that carries prose rather than counts and
     hashes.
     Fields: `agent_id`, `scheme_version`, `period_start`, `period_end`, `generated_at`,
     `revision`, `summary_text` (the note itself), `prompt_hash` (SHA-256 of the prompt that wrote
     it), `ledger` (`hash` + `parent_hash`), `signature`. The note is written on your machine by
     *your* AI from your own window titles (item 2 below), so this is where title-*derived* text
     reaches tenby10 — see rows 4 and 9, and §5 for what the signature covers.
   - **Withdrawals** (`withdrawal_payload`, [sync.rs:185](daemon/src/sync.rs#L185),
     `POST /api/v1/summaries/withdraw`): `agent_id`, `scheme_version`, `period_start`,
     `withdrawn_at`, `ledger` (`hash` + `parent_hash`), `signature`. Deliberately short — it names
     *which* day is being taken back and *when*, and never restates the text, so a withdrawal cannot
     smuggle a second version of a note into the record.
   - **Blobs a record names** (`upload_config`, [sync.rs:57](daemon/src/sync.rs#L57),
     `POST /api/v1/config`): `agent_id`, `config_hash`, `config_blob`. Two kinds of blob share this
     endpoint, which is a plain SHA-256-keyed store: the effective config a slot was scored under
     (your app lists, engine mode, synthetic-detection flag and the AI scoring prompt, #62/#80), and
     the prompt a work note was written with (#147). A blob is sent **only after** the cloud rejects
     the record that names it with HTTP 428 ([sync.rs:49](daemon/src/sync.rs#L49)) — no speculative
     pre-upload — so a relying party can always resolve the rules behind a score or a sentence.

   **Timing, and how a note can be stopped.** A note does not go up when it is written. It waits out
   a 12-hour correction window (`SUMMARY_CORRECTION_WINDOW_SECS`,
   [sync.rs:166](daemon/src/sync.rs#L166)) on your machine, visible in your own dashboard first:
   `get_unsynced_summaries` ([db.rs:1726](daemon/src/db.rs#L1726)) will not return a note until
   `generated_at` is older than that. **Withdraw it before the window closes and it never travels at
   all** — the same query drops withdrawn notes, and the note also leaves the local chain, so the
   records after it still link to what the cloud holds (§5). Withdrawal *records* are exempt from
   the wait and upload immediately, because taking something back is useless if it queues. Unsigned
   rows are never uploaded either, so nothing syncs before you enroll. **Pairing starts the shared
   record.** Slots recorded before you pair stay on this machine for good, and the first slot signed
   after it links to genesis (#180, §5). A note written before you pair stays on your machine too, in
   your own dashboard only, and after pairing no note is written for a day that ended before it
   (#179, §5).

   **Never sent:** raw keystrokes, and raw window titles — no payload above has a title field. The
   one thing that can carry information *derived* from a title is the work note's `summary_text`, and
   what keeps a title out of that sentence is the prompt, not a filter (row 9).

2. **Your own LLM provider — opt-in, BYOK.** [llm.rs](daemon/src/llm.rs) posts directly to the
   provider *you* configure with *your* API key — this goes to your provider, not to tenby10. The
   defaults are `api.openai.com` ([llm.rs:15](daemon/src/llm.rs#L15)), `api.anthropic.com`
   ([llm.rs:17](daemon/src/llm.rs#L17)) and `generativelanguage.googleapis.com`
   ([llm.rs:19](daemon/src/llm.rs#L19)); `llm_base_url` overrides any of them, so you can point the
   client at an OpenAI-compatible gateway or at a local Ollama and keep inference on-device.
   `validate_base_url` ([llm.rs:66](daemon/src/llm.rs#L66)) refuses plain `http` for anything that is
   not loopback. Nothing is reachable unless a provider is configured: `get_llm_provider`
   ([llm.rs:398](daemon/src/llm.rs#L398)) returns `None` on an empty provider, an invalid base URL,
   or a missing key for a remote endpoint — and the default config ships empty, so the default is
   off.

   Two different calls reach it, on two different conditions:
   - **Slot scoring** — only when `engine_mode == "llm"`
     ([daemon.rs:896](daemon/src/daemon.rs#L896)). Payload: one line per minute of the slot with its
     local wall-clock time (HH:MM), the app name, the **window title**, key/click/scroll counts,
     cursor travel in pixels, and the daemon's own rule-based state for that minute (#111). All of
     it goes to the provider *you* configured; nothing new is sent to tenby10. The reply is a
     short reasoning and a one-word verdict for each minute (`MINUTE_VERDICTS_RULE`,
     [llm.rs](daemon/src/llm.rs), appended after any scoring prompt, #186). When the reply has a
     verdict for every minute, the slot's category counts are tallied from those verdicts, and its
     focus score is computed from that tally: ten points per productive or meeting minute, the same
     arithmetic rules mode uses (`credited_score`, #190). The model judges the minutes; it does not
     choose the number, and any score it writes is ignored. Flagged minutes and meeting minutes
     past the silence cap keep their rule-based state (`tally_from_verdicts`,
     [daemon.rs](daemon/src/daemon.rs)). A reply without a verdict for every minute is treated as
     failed, and the slot is scored by the rules alone. A model can judge the same minutes
     differently on another run, so an AI-scored slot records what the model said, not a result
     anyone can recompute; the rule engine's active and idle segment counts are signed beside it.
     The per-minute verdicts themselves are kept locally for the slot drill-down and are not
     uploaded.
   - **Daily work note**: when the AI switch is on (`engine_mode == "llm"`), a provider is
     configured, and you have not opted out (`disable_work_summaries`). The three conditions are
     one rule, `work_notes_enabled` ([daemon.rs:478-484](daemon/src/daemon.rs#L478)), which the
     note pass checks before it asks for a note ([daemon.rs:699](daemon/src/daemon.rs#L699)). With
     the AI switch off, no note is written. Payload: the day's activity digest (`activity_digest`,
     [db.rs](daemon/src/db.rs)) — up to 60 chronological runs of the form
     `"09:10–09:52 (42m) — App: Window title"` (#113), drawn only from slots that cleared the
     focus bar and only from minutes with real input, so an unbilled personal browse never
     reaches the model.
   - **Private daily debrief** (#113) — when the AI engine is on and a provider is configured
     (`generate_pending_debriefs`, [daemon.rs](daemon/src/daemon.rs)). Payload: the day's episode
     lines (span, app, **window title**, counts, state), *unfiltered by billability* — this feeds
     a document that never leaves the machine (§1a). On an ordinary day the Distracted and Idle
     episodes are withheld from the request entirely; they are included only when the day's
     credited time falls well below presence (`debrief::needs_reconciliation`,
     [debrief.rs](daemon/src/debrief.rs)), which is also the only case where titles from
     distracting apps reach the provider. The output is stored locally, is never uploaded, and
     expires after 30 days unless kept.

   Text only in all three cases; no image exists to send (§3).

3. **Dashboard webfont — self-hosted.** The dashboard font is embedded as a `data:` URI
   ([dashboard.rs](daemon/src/dashboard.rs)); opening the local dashboard makes **no** third-party
   requests.

4. **Update check — on by default, one switch turns it off.** The desktop app asks GitHub whether a
   newer release exists ([update_check.rs](desktop/src-tauri/src/update_check.rs)).
   - **What is contacted:** `GET https://api.github.com/repos/pivotalpoint-io/tenby10/releases/latest`
     (`RELEASES_API`), GitHub's public API for this repository. No tenby10 server is involved.
   - **How often:** at most once every 24 hours, the first look two minutes after launch. The time of
     the last check is kept in `~/.tenby10/update_check.json`, so restarting the app does not check
     again. Development builds never check.
   - **What is sent:** the request line, `User-Agent: tenby10-update-check` and an `Accept` header.
     No query string, no cookies, no account, no device ID, no key, and not even the installed
     version: the reply's `tag_name` is compared with the running version on this machine. Like any
     request, it shows GitHub your IP address and the time.
   - **What it does with the answer:** nothing is downloaded or installed. A newer release shows a
     banner in the app and a "Get tenby10 x.y.z" item in the tray menu, both of which open the
     newest release on GitHub, `https://github.com/pivotalpoint-io/tenby10/releases/latest`
     (`RELEASE_PAGE`). That address is fixed in the code, never taken from the reply, and a tag
     that is not a plain `x.y.z` is ignored.
   - **How to turn it off:** Settings → Connect → **Check for updates**, which sets
     `disable_update_check: true` in `~/.tenby10/config.json`. The setting is read before every
     check, so it applies without a restart.

5. **Usage report: off by default, sent only if you switch it on.** The desktop app can tell
   tenby10 once a day that this install is in use
   ([usage_report.rs](desktop/src-tauri/src/usage_report.rs)). Nothing is sent before you say yes.
   - **How it is switched on:** the home screen asks once, "Share usage counts?", and Settings →
     Connect → **Share usage counts** holds the switch. Either sets `share_usage_counts: true` in
     `~/.tenby10/config.json`. A missing or unreadable setting means off. The setting is read
     before every send, so turning it off applies without a restart. It is not part of the
     scoring configuration, so it never changes the config hash in a signed slot.
   - **What is contacted:** `POST {cloud base url}/api/v1/usage` (`USAGE_PATH`), on the same base
     URL as cloud sync (item 1), by default `https://tenby10.pivotalpoint.io`. No cookies, no auth,
     redirects not followed, a 20-second timeout.
   - **How often:** at most once every 24 hours. The first report goes right after you say yes,
     unless one went in the last 24 hours; after that the app looks once an hour whether a day
     has passed. The time of each try is written to `~/.tenby10/usage_report.json` before the
     request, so a restart does not send again, and a failed try waits a day rather than
     retrying. Development builds never send.
   - **What is sent:** the request line, `Content-Type: application/json`,
     `User-Agent: tenby10-usage-report`, the standard `Host`, `Accept` and `Content-Length`
     headers, and a body of exactly seven fields, built in one place (`build_report`):
     ```json
     {"schema":1,"app_version":"0.10.1","os":"macos","install_week":"2026-W51","stage":"recording","active_days_7":5,"ai":false}
     ```
     - `schema`: the format of the body, `1`.
     - `app_version`: the version of the app.
     - `os`: `macos`, `windows` or `linux`.
     - `install_week`: the ISO week (`YYYY-Www`) in which the app first ran on this machine, as
       best known locally: the week of the earliest local record, or, with none, of the first
       launch of a build that has this feature. It is worked out once and kept in
       `~/.tenby10/home_prompts.json`, and only a value of exactly that form is ever sent.
     - `stage`: how far setup got, the furthest of `opened` (the app runs but a permission it
       needs is missing, by the same check as the home screen's permissions banner, so never on
       Windows or Linux), `ready` (permissions in place, nothing recorded yet), `recording` (at
       least one ten-minute record exists) and `connected` (this computer is paired).
     - `active_days_7`: how many of the last seven local calendar days, today and the six before
       it, have at least one ten-minute record with a focus score above zero, from 0 to 7
       (`count_active_days`, [db.rs](daemon/src/db.rs)).
     - `ai`: whether the AI scoring switch is on with a provider chosen.
   - **Never sent:** no install ID, account, device or agent ID, key, cookie or auth header, and
     no hours, scores, app names, window titles, notes or rules. Locked by
     `the_body_has_exactly_the_seven_fields`, which fails if a field is added.
   - **What the answers can tell.** The report has no identifier, but while there are few
     installs the answers themselves can single one out: the same operating system and install
     week the next day is recognisably the same install. No name, account, key or address is
     attached. Like any request, it shows the server your IP address and the time. What the
     server keeps is decided by the tenby10 cloud, which is not part of this repository, so this
     describes it as stated on 2026-12-16: it keeps a count per day and per set of answers, and
     neither the IP address nor the time of day.
   - **What it does with the answer:** nothing. Success is HTTP 204; any other reply counts as a
     failed try.
   - **How to turn it off:** Settings → Connect → **Share usage counts**, or set
     `share_usage_counts` to `false` in `config.json`.
   - **What you can see:** Settings → Connect → **See what is sent** shows the fields and values
     that would go now, built by the same function as the request, one per line so they can be
     counted; the request sends the same fields and values on one line. Settings also shows when a
     report was last sent. The last body, exactly as sent, and when are kept in
     `~/.tenby10/usage_report.json`.

6. **Feedback you send: only when you press Send.** The feedback form opens inside the app window
   ([feedback.rs](desktop/src-tauri/src/feedback.rs)). Opening it, picking an answer and typing
   send nothing.
   - **Where it opens:** the **Feedback** button at the top of the home screen, **Tell us** on the
     feedback card, and **Send feedback** at the bottom of Settings.
   - **What is contacted:** `POST {cloud base url}/api/v1/feedback` (`FEEDBACK_PATH`), on the same
     base URL as cloud sync (item 1), by default `https://tenby10.pivotalpoint.io`. No cookies, no
     auth, redirects not followed, a 10-second timeout. Development builds send too, to their own
     base URL, since a request only ever goes on a press.
   - **How often:** once for each press of Send. A send that fails is not retried on its own.
   - **What is sent:** the request line, `Content-Type: application/json`,
     `User-Agent: tenby10-feedback`, the standard `Host`, `Accept` and `Content-Length` headers,
     and a body of exactly six fields, built in one place (`build_feedback`):
     ```json
     {"schema":1,"app_version":"0.10.1","os":"macos","use":"client","message":"Works well.","reply_to":"name@example.com"}
     ```
     - `schema`: the format of the body, `1`.
     - `app_version`: the version of the app.
     - `os`: `macos`, `windows` or `linux`.
     - `use`: your answer to "What do you use tenby10 for?", one of `client`, `employer`, `team`,
       `self`, `trying` and `other`, or `null` if you picked none.
     - `message`: what you wrote, trimmed, with line endings made `\n`, at most 2,000 characters.
       It is empty if you only picked an answer.
     - `reply_to`: the address you typed for a reply, or `""`.

     The app refuses to send a form with neither an answer nor a message, or with a reply address
     that does not look like one.
   - **Never sent:** no install ID, account, device or agent ID, key, cookie or auth header, and
     no hours, scores, app names, window titles, notes or rules. Nothing is read from
     `home_prompts.json` or the local database to build it. Locked by
     `the_body_has_exactly_the_six_fields`, which fails if a field is added.
   - **Nothing is written to disk.** Text you have not sent stays in the window while the app is
     open, and is gone when it quits. After a confirmed send, the app notes in
     `home_prompts.json` that the feedback card is done, and nothing else.
   - **What it does with the answer:** shows it. HTTP 204 means sent. HTTP 429 says the server is
     taking no more feedback for now. Any other reply, or none, says it was not sent, and your
     text stays in the form to try again, copy, or email instead.
   - **What the server does with it:** decided by the tenby10 cloud, which is not part of this
     repository. tenby10's privacy policy describes it: feedback arrives as an email, and it is
     not kept in the site's database. Like any request, it shows the server your IP address and
     the time.
   - **What you can see:** **See exactly what is sent** in the form shows the fields and values
     that would go now, built by the same function as the request, one per line; the request
     sends the same fields and values on one line.

Apart from the update check, which sends nothing of yours, the usage report, which sends seven
fields and only if you switch it on, and feedback, which goes only when you press Send, that is
every request the client makes.
What the cloud receives is category- and count-level summaries, hashes, your config, and — once you
connect an AI — three or four sentences per day describing the work. It never receives the raw
keystrokes, screens, or window titles behind any of it.

**Links the app opens in your browser or mail app.** Some buttons open a page or a new email:
- the dashboard page where a pairing code is made,
  `https://tenby10.pivotalpoint.io/dashboard/add-device` (Settings → Connect → **Get a pairing
  code**);
- this repository, `https://github.com/pivotalpoint-io/tenby10` (**Star on GitHub**);
- a new email to `tenby10@pivotalpoint.io` (**Email us** at the bottom of Settings, and **Email it
  instead** when the feedback form could not send). Its subject names the app version and your
  operating system, and the body is empty. It goes nowhere until you send it from your mail app;
- the newest release on GitHub (item 4).

Each address is fixed in the code, in [links.rs](desktop/src-tauri/src/links.rs) and as
`RELEASE_PAGE` in [update_check.rs](desktop/src-tauri/src/update_check.rs). The window names which
link to open and cannot hand over an address of its own: it is not granted the opener plugin's own
commands ([default.json](desktop/src-tauri/capabilities/default.json) lists only `core:default`),
so the Rust side is the only place that opens anything. A link opens only when you press its
button, and it is your browser or mail app that loads it: the app requests none of these addresses
itself.

---

## 3. Screen capture: there isn't any

tenby10 does not read the pixels on your screen. This is not a setting — there is no capture code in
the client, so there is nothing to enable, misconfigure, or push down from a managed profile.

Verify it yourself; all three return nothing:

```bash
# Capture APIs, case-sensitively. Two symbols look like capture and are not, so a looser
# pattern reports hits and reads like a caught lie — run the second grep and read all five
# lines it returns rather than taking this on trust:
#   CGDisplayIsAsleep            (sys_state.rs)  asks whether the screen is powered off, so the
#                                                daemon can skip that minute. Reads no pixels.
#   CGPreflightScreenCaptureAccess, Privacy_ScreenCapture  (platform/macos.rs)  ask whether the
#                                                Screen Recording permission was granted, and
#                                                open the pane where you grant it. macOS
#                                                withholds *window titles* without it (§1).
grep -rnE "CGDisplayCreateImage|CGWindowListCreateImage|CGDisplayStream|BitBlt|GetDIBits|screencapture|imageops" daemon/src/ desktop/src-tauri/src/
grep -rniE "CGDisplay|ScreenCapture" daemon/src/ desktop/src-tauri/src/   # the five benign lines
grep -rn "image" daemon/Cargo.toml         # no imaging crate is even a dependency
ls ~/.tenby10/screenshots 2>/dev/null      # removed on upgrade; never recreated
```

Earlier versions (≤ v0.2.x) captured one heavily-blurred JPEG per 10-minute slot and kept it locally,
never uploading it. That subsystem was deleted rather than left switchable — see ADR 0018 — and the
first run of a current build deletes the old `~/.tenby10/screenshots/` folder
([env.rs `purge_legacy_screenshots`](daemon/src/env.rs)).

**Why macOS still asks for Screen Recording.** The app reads *window titles*, and macOS withholds
`kCGWindowName` from any process without that grant — titles come back empty. So the permission is
held for text metadata, not pixels. The settings page reports whether titles are actually readable
(`window_titles_ok`), which is ground truth rather than a cached TCC preflight.

---

## 4. Are the scoring rules fair?

All classification is isolated in one pure module so it can be read and unit-tested without the
capture loop (ADR 0002). A minute is sorted into exactly one state by a fixed priority order in
`evaluate_minute` / `evaluate_stored_minute` in [evaluator.rs](daemon/src/evaluator.rs):

1. **Anti-cheat first** — mouse jiggler or keyboard macro → `Tampered`
   (`is_mouse_jiggler` / `is_keyboard_macro` in [evaluator.rs](daemon/src/evaluator.rs)).
2. **Distraction** — active app/title matches your `distracting_apps` list → `Distracted`
   (the `distracting_apps` check in [evaluator.rs](daemon/src/evaluator.rs)).
3. **Active** — any keystroke, click, or scroll → `Active`
   (the input check in [evaluator.rs](daemon/src/evaluator.rs)).
4. **Meeting** — no input but the active window is a genuine meeting → `Meeting`
   (`meeting_context` in [evaluator.rs](daemon/src/evaluator.rs)). Matching is hardened (#97) and
   carries a **confidence** (#126):
   - **Strong** — a **native meeting app** by application name, a platform's own **title shell**
     (`Meet - …`, `… | Microsoft Teams`, `… - Zoom`, Webex, Slack huddles), or a Google Meet
     **URL/code** in the title. None of these follow from renaming a window.
   - **Weak** — a **whole-word** title keyword and nothing else, so "Meeting notes" is not a meeting
     and `myzoomrecording.mp4` is not a meeting, but a tab a user renames to `zoom` still matches at
     this tier.

   A browser-hosted call is also **carried across minutes** (`MinuteScanner`): Zoom's web client
   titles its join page `Join from Zoom Workplace app - Zoom` and then retitles the tab to the
   meeting topic alone, so after the first minute nothing in the window identifies a meeting. The
   join page is what licenses the next title to be adopted; an unrelated window, an app switch, or a
   gap in the record (locked or asleep) ends the session, and it is bounded at
   `MEETING_SESSION_MAX_MINUTES`.

   To stop a spoofed/idle "meeting" window from billing a slot on zero interaction, only a bounded
   number of **consecutive** no-input meeting minutes count as active — `MEETING_NO_INPUT_STREAK_CAP`
   on weak evidence, which keeps a fully silent weak-tier slot below the billable gate, and
   `MEETING_NO_INPUT_STREAK_CAP_STRONG` on strong evidence, where the spoof the bound exists to stop
   is not available. The streak resets on any real input (see `aggregate_slot` in
   [daemon.rs](daemon/src/daemon.rs)). The bound also holds in LLM mode: demoted minutes are removed
   from the ceiling the LLM score may claim (`meeting_creditable_ceiling`), and the LLM's
   per-minute verdict cannot count them as meeting or productive time (`tally_from_verdicts`).

   None of this proves a human was present in the call. It establishes that a meeting window was
   frontmost, which is what the signals available without capturing audio or pixels can show.
5. **Passive review** — no input but a `productive_apps` app *and* you were recently active →
   `PassiveReview` ([evaluator.rs](daemon/src/evaluator.rs)). "Recently" is
   `RECENT_ACTIVITY_WINDOW_MINUTES`, deliberately short: crediting a longer pause is contextual idle
   forgiveness (ADR 0011), which grants it only when work genuinely resumes.
6. **Idle** otherwise.

The lists (`distracting_apps`, `productive_apps`, `meeting_apps`) are **user-configurable** and live
in your local `config.json` ([config.rs:74-100](daemon/src/config.rs#L74)); defaults at
[config.rs:8-18](daemon/src/config.rs#L8). Nothing is hard-coded against you.

**Anti-cheat heuristics are explicit and inspectable** in [entropy.rs](daemon/src/entropy.rs) — and
are honest **speed bumps**, not a wall: the code ships with the client, so a determined cheater can
tune around any fixed rule. They score the *structure* of input over a rolling multi-minute window
and bias toward never flagging a real person:
- Keyboard macro = inter-key timing too regular *for its own rate* (low coefficient of variation), so
  jittered and low-rate (~1/min) macros are caught, not just near-constant ones.
- Mouse jiggler = a long path confined to a tiny region (in-place jiggling), or robotically constant
  speed and direction. The velocity-CoV guard leaves genuine fast human swipes alone.
- The buffers are **not** cleared each minute (`clear_entropy_window` only fires on pause/lock), so
  low-rate automation becomes visible as samples accumulate. Adaptive detection that must stay hidden
  from a source-reading cheater is a server-side concern, not part of this client.

**Scoring is deterministic and forgiving of thinking time:**
- Fixed 10-minute denominator so you can't game a 100% off one active minute
  ([daemon.rs:785-786](daemon/src/daemon.rs#L785), ADR 0006).
- 5-minute delayed "idle forgiveness" for reading/thinking pauses at slot boundaries
  ([daemon.rs:727-783](daemon/src/daemon.rs#L727), ADR 0011).

**The rules are locked by tests** — read these to see the intended behavior as executable spec:
- the `tests` module in [evaluator.rs](daemon/src/evaluator.rs) — active / passive / idle /
  distraction / jiggler, meeting confidence tiers, and browser-hosted meeting continuity.
- [entropy.rs:204-418](daemon/src/entropy.rs#L204) — human vs macro keyboard, human vs jiggler mouse.
- the `tests` module in [daemon.rs](daemon/src/daemon.rs) — full-slot aggregation, partial-slot ADR-0006,
  idle-forgiveness approved/rejected, and the v2 config-hash binding.

Run them with `cd daemon && cargo test`.

---

## 5. Local storage & tamper-evidence

- Everything lives under `~/.tenby10/` (or `~/.tenby10_dev/` in debug); overridable via
  `TENBY10_HOME` — see [env.rs](daemon/src/env.rs). On Windows that is `%USERPROFILE%\.tenby10\`, and
  the folder has the permissions of the user's profile; the app sets none of its own there.
- **Data from earlier Windows builds moves there.** Windows builds up to v0.11.0 used `\tmp\.tenby10\`
  on the current drive, normally `C:`, where other accounts on the same computer can usually read and
  change it, settings included
  ([GHSA-388p-m7qx-q3w9](https://github.com/pivotalpoint-io/tenby10/security/advisories/GHSA-388p-m7qx-q3w9)).
  The first start of a later build copies this account's files into the profile and then deletes the
  old ones ([data_move.rs](daemon/src/data_move.rs)). It never overwrites a folder already in the
  profile, and it neither takes nor deletes files owned by another account. If the copy can't finish,
  the app keeps using the old folder and tries again on the next start. Locked by the `tests` module
  in the same file.
- **The move keeps your settings as they were.** If another account changed `config.json` in the old
  folder, the change comes along. The one to check is `llm_base_url`, "API Base URL" in Settings: it
  decides where your AI provider key, app names and window titles are sent (§2 item 2). The advisory
  lists what to do.
- Slot summaries are hash-chained with SHA-256 over a **canonical payload covering every stored
  field** (score, segments, keystrokes, clicks, app categories, LLM reasoning hash, **effective-config
  hash**, parent link) — `canonical_slot_payload` in [db.rs](daemon/src/db.rs). Hand-editing *any* field
  of the SQLite file breaks the chain; `verify_ledger_integrity` re-derives and compares it.
- **The scoring rubric is bound in (v2, #62).** The payload includes a SHA-256 of the effective config
  (your app lists and rules, plus the AI scoring prompt), so a score can't be silently divorced from the rules that
  produced it. The exact config blob is uploaded on demand — the cloud refuses a slot naming a config
  it does not hold, and sync backfills it then (§2) — so a relying party can always inspect it. Locked by
  `test_v2_payload_binds_config_hash` and the cross-language vector `test_v2_canonical_vector_matches_cloud`.
- Once you enroll, each slot is also **Ed25519-signed with your key** (private key in the OS
  keychain). This closes the obvious hole in a bare hash chain: an attacker who edits a row and then
  re-computes its hash to hide the edit still cannot produce a valid signature without your key, so
  verification fails. Slots written before enrollment are unsigned (hash-chain tamper-evidence only).
- **Pairing starts the shared record (#180).** Each slot links to the previous slot on its own chain:
  signed slots to the previous slot signed by the same key, starting at genesis, which is where the
  cloud's record for that key starts; unsigned slots to the previous unsigned slot. Slots recorded
  before pairing therefore stay on this machine on a local chain and are never uploaded, and
  `verify_ledger_integrity` checks each chain on its own. Slots signed by earlier builds linked to the
  previous slot of any kind, so the first one after pairing could link to an unsigned slot. Before
  each upload, `relink_unsent_slots` re-links, re-hashes and re-signs signed slots from the first
  wrong link on, with the same key. It changes no hour, score, timestamp or config hash, and it acts
  only when every slot it would touch has never been uploaded and still matches its stored hash and
  signature, so nothing the cloud holds changes and a slot edited on disk is never re-signed. Locked by
  `test_hours_tracked_before_pairing_do_not_hold_up_hours_after_pairing` (in [db.rs](daemon/src/db.rs)
  and, against a stand-in for the cloud's chain check, in [sync.rs](daemon/src/sync.rs)),
  `test_unsent_slots_signed_behind_pre_pairing_slots_are_relinked`,
  `test_relink_leaves_uploaded_slots_alone` and `test_relink_never_re_signs_a_slot_edited_on_disk`.
- **Honest scope.** This is *tamper-evidence and self-asserted authorship on a machine you control*,
  not encryption and not third-party proof: you hold the signing key, so anyone with your key (i.e.
  you) can still fabricate a self-consistent, self-signed ledger. Verifying a report *to a
  counterparty who does not trust you* is out of scope for this local client and not part of this
  repository. Locked by tests in [db.rs](daemon/src/db.rs): `test_signature_defeats_the_recompute_attack`,
  `test_signed_slot_roundtrip_and_wrong_key_rejected`, `test_unsigned_row_recompute_is_not_detected`.

### The work-note ledger

Daily work notes (§2) are the one record type whose *text* leaves the machine, so they get the same
construction as slots — hash-chained and, once enrolled, Ed25519-signed — on a **separate** chain, so
a stalled note never blocks an hour from syncing or the reverse (`work_summaries` table,
[db.rs:582](daemon/src/db.rs#L582); locked by `test_summary_chain_is_independent_of_slots`).

- **The text is inside the signature.** `canonical_summary_payload`
  ([db.rs:288](daemon/src/db.rs#L288)) folds `summary_text` to a SHA-256 and signs that, so the
  signature covers the exact words without the signable string growing with the note. Edit the text
  in SQLite and the row stops verifying (`test_edited_summary_text_is_detected`); recompute the hash
  to hide the edit and the signature still fails
  (`test_signature_defeats_summary_recompute_attack`). What lands in the cloud is therefore provably
  the text that was signed.
- **Lateness is visible.** `generated_at` is inside the signed payload, so what is being signed is
  "this text described this period, and it was written at this moment". A note backdated to look
  contemporaneous cannot be re-signed without your key.
- **The prompt is bound in (v2).** The payload also carries the SHA-256 of the prompt that produced
  the note (`SUMMARY_SCHEME_VERSION`, [db.rs:64](daemon/src/db.rs#L64)), and the cloud will not
  accept a note until it holds that prompt (#147), so a reader can always see the rules behind the
  words. That is what makes the limit in row 9 checkable rather than merely asserted — it evidences
  the instruction, not the model's obedience to it.
- **Corrections append, never edit.** A revision is a new row with a higher `revision` for the same
  period (`revise_work_summary`, [db.rs:1201](daemon/src/db.rs#L1201)); the earlier revision stays in
  the ledger and stays signed. Readers take the highest revision.
- **One original per day.** A day has at most one revision 0. The insert decides that inside the
  same transaction that reads the chain head and appends (`insert_work_summary`,
  [db.rs:1179](daemon/src/db.rs#L1179); `test_second_original_for_a_day_is_not_kept`), and only one
  note pass runs at a time.
- **Records that never left the machine can be re-linked, for three reasons.** The first: installs from
  before that check could hold a second revision 0 for a day whose first had already uploaded. The
  cloud refuses it, and since notes upload in chain order, the records behind it would wait
  indefinitely. When the cloud refuses a note for that reason, `drop_unsent_duplicate_note`
  ([db.rs:1424](daemon/src/db.rs#L1424), called from `sync_work_summaries`,
  [sync.rs:255](daemon/src/sync.rs#L255)) removes the second copy and re-links, re-hashes and
  re-signs every record after it with the same key. It acts only if this machine uploaded a note for
  that day and revision, nothing after the duplicate has uploaded, and every signed record after it
  carries the enrolled key; otherwise it changes nothing. Each record keeps its text, period and
  `generated_at`, so nothing the cloud holds, and nothing a reader has seen, changes
  (`test_unsent_duplicate_is_dropped_and_the_rest_rechained`,
  `test_duplicate_recovery_refuses_what_it_cannot_prove_safe`). The dashboard says when notes are
  more than a day past their correction window and still have not uploaded.
- **A note withdrawn before it uploads leaves the chain.** That is the second reason. The note never
  travels, so nothing the cloud holds can link to it. `withdraw_work_summary` takes every revision of
  that day that has not uploaded out of the chain and, in the same transaction, re-links, re-hashes
  and re-signs the records after it, none of which has left the machine either. The withdrawal then
  links to the new head. The withdrawn note stays on disk with its text and its own signature. If a
  record after it has uploaded, or a signed record would need re-signing without the key, the
  withdrawal changes nothing and returns an error
  (`test_withdrawing_an_unsent_note_keeps_later_notes_uploading`,
  `test_withdrawing_an_unsent_correction_keeps_the_chain_whole`,
  `test_withdrawal_that_cannot_re_sign_changes_nothing`).
- **Notes from before pairing stay outside the chain.** That is the third reason. A note written
  before you pair is unsigned, because the key does not exist yet, and it is never uploaded. The
  chain is made of signed records only (`ON_CHAIN`, [db.rs](daemon/src/db.rs)), so the first signed
  note starts it. A note from before pairing is not signed later: a signature added afterwards
  would vouch for text that nothing protected while it sat on disk. Installs from before this rule
  can hold a signed note linked to an unsigned one, which the cloud refuses. Before each upload,
  `relink_summary_chain` (called from `sync_work_summaries`, [sync.rs](daemon/src/sync.rs)) finds
  the first record whose link does not match the record before it, then re-links, re-hashes and
  re-signs that record and every one after it. It acts only if none of them has uploaded and all
  carry the enrolled key; otherwise it changes nothing. Each record keeps its text, period and
  `generated_at`, so its correction window is unchanged
  (`test_notes_written_before_pairing_stay_local_and_later_notes_upload`,
  `test_a_chain_held_up_by_a_note_from_before_pairing_recovers`,
  `test_relinking_never_touches_what_has_uploaded`). After pairing, the note pass writes no note
  for a day that ended before the first pairing (`paired_at`, recorded by `config_for_enrollment`
  and kept on a re-pair; `test_no_note_is_written_for_a_day_before_pairing`).
- **Withdrawal is its own signed record, not a mutable flag.** `withdraw_work_summary`
  ([db.rs:1317](daemon/src/db.rs#L1317)) appends a separate `kind = 'withdrawal'` row with its own
  canonical form ([db.rs:337](daemon/src/db.rs#L337)) — period and moment only, never the text. The
  local `withdrawn` column is deliberately **outside** the signed payload: withdrawing is a decision
  about sharing from now on, not an assertion about the past, and the past is what a signature
  covers. A flag on its own would be an instruction anyone could send about anyone's note; the
  signature is what lets the cloud act on it. Locked by
  `test_withdrawal_is_a_signed_record_on_the_same_chain` and `test_forged_withdrawal_fails_verification`.
- `verify_summary_chain` ([db.rs:1953](daemon/src/db.rs#L1953)) walks the chain the way an auditor
  would — every link, every hash, every signature — re-deriving each row under its own kind, so a
  withdrawal that tried to pass as a note (or the reverse) fails there. A note withdrawn before it
  uploaded is outside the chain, so nothing has to link to it, but its own hash and signature are
  still checked against the link it was written with.
- **Honest scope, same as above, plus one more limit.** This is still a ledger you sign with your own
  key: it evidences integrity and authorship, not that the sentence is true. And withdrawal is a
  signed *request* travelling upstream — the client can stop sending a note, and can tell the cloud
  to stop showing one, but nothing in this repository can make a copy that has already left forget
  it. Withdrawing inside the 12-hour window is the only case where the note demonstrably never
  travelled (§2).

---

## 6. Known gaps — where copy over-claims vs. the code

These are the things an honest auditor will find. None leak keystrokes or raw screens, but they are
real mismatches to close:

- **G1 — CLOSED (removed, not fixed).** A `send_screenshots` toggle used to imply a multimodal
  data flow that was never wired up. Instead of implementing it, the whole screenshot subsystem was
  deleted (ADR 0018): no toggle, no capture code, no image path to any provider. See §3.

- **G2 — CLOSED for the signing key; narrowed for the API key (#94).** `private_key` and
  `llm_api_key` live in the OS keychain and `config.json` is written sanitized with those fields
  blanked ([config.rs](daemon/src/config.rs)), so nothing sensitive is at rest in plaintext. What
  used to be the caveat here — `get_agent_config` returning the in-memory config *including* both
  secrets so the settings form could render them — is gone. `get_agent_config` now returns a
  redacted view ([lib.rs](desktop/src-tauri/src/lib.rs)) with no `private_key` field at all and no
  API key value, only a boolean `llm_api_key_set`. The Ed25519 signing key never crosses the IPC
  boundary into the webview in either direction, so no markup-injection bug in that window could
  reach it. The BYOK API key is write-only: it travels app → backend when you type one and is
  never handed back.

  Two things an auditor should still weigh. First, the API key does cross that boundary on the way
  in, which is unavoidable — you have to type it somewhere. Second, `withGlobalTauri` is still on,
  so `window.__TAURI__` is present; note that turning it off would not remove the IPC surface,
  because `window.__TAURI_INTERNALS__.invoke` is injected by Tauri regardless and can call any
  registered command. What actually bounds that surface now is the Content-Security-Policy the app
  ships with (`default-src 'self'`, `script-src 'self'` with no `unsafe-inline`, `connect-src`
  limited to Tauri's own IPC scheme) — injected script cannot load, and cannot reach any remote
  host to send anything to.

  One related failure was closed with it. `save_config` used to read an empty secret as a keychain
  *delete*, and the settings form avoided wiping the signing key only by re-fetching the whole
  config and posting it back. Now that the form never receives it, `save_agent_config` takes a
  payload that structurally cannot express a secret and merges it into the stored configuration,
  so anything the form does not own is preserved by never leaving the backend. The delete-by-
  omission hazard underneath it is gone as well (#109): a secret left empty is one the caller is
  not carrying, so `save_config` leaves the stored one alone, and removing one takes an explicit
  `ClearSecrets` from the layer that knows the user emptied the field. `load_config` also overlays
  the keychain when `config.json` is missing, rather than handing back a config with no secrets on
  it. Locked by `a_save_cannot_delete_a_signing_key_it_never_received` and
  `only_an_explicit_clear_removes_a_secret` ([config.rs](daemon/src/config.rs)), and by
  `a_save_without_secrets_leaves_the_keychain_intact` and
  `a_save_with_no_config_file_still_keeps_a_stored_signing_key`
  ([lib.rs](desktop/src-tauri/src/lib.rs)).

- **G3 — NARROWED (#83).** A work note (§2) is written from window titles by your own AI, and this
  used to rest entirely on `default_summary_prompt` asking the model not to quote one
  ([config.rs:51](daemon/src/config.rs#L51)) — a model behaviour, not a mechanism. Two mechanisms now
  sit under it. Captured text is wrapped in explicit untrusted-data markers before it reaches either
  prompt, and the daemon refuses to sign a note that reproduces a run of any window title from the
  period ([untrusted.rs](daemon/src/untrusted.rs)); a refused note is simply left unwritten, the same
  honest failure as the AI being unreachable. `sanitize_note` ([llm.rs](daemon/src/llm.rs)) also now
  rejects a reply carrying those markers back.

  What remains a gap: the echo check catches a verbatim run, not a paraphrase, so a model that
  *describes* a client's name rather than quoting a title can still put it in the note. The markers
  are a strong instruction to a model, not a guarantee — this client is source-available, so the
  marker text is public. Two things still bound the rest: the prompt's hash is bound into the signed
  record so a reader can see which rules were in force (§5), and the 12-hour correction window means
  you see the note in your own dashboard before anyone else can (§2). Count it as narrowed, not
  closed.

---

## 7. What someone you share a link with sees

A verified link is the only way anyone else sees your record, whether you send it to a client or to
a manager. There is one kind of page, so a manager sees exactly what a client would. A team link
([below](#if-you-join-a-team)) is that page with three settings fixed. The page is rendered by the
tenby10 cloud, which is not part of this repository, so this section describes that page as of
2026-10-21. What bounds it is §2: a link can only show what your machine uploaded, and
commands 3 to 5 in [How to verify](#how-to-verify) prove what that is.

**What the page shows**, for the period set when the link was created:

- the name on the link (the one typed when it was created, or your account name), the label for the
  person it was made for, and the period
- your active time, the days you worked, and how many ten-minute intervals counted out of those
  logged
- an average focus figure for the period, for each day and for each hour, unless the link was created
  with averages hidden
- every logged ten-minute interval, with fully idle ones left out: its start time, its focus score
  (how much of the ten minutes was active work), whether it counted, and its minutes by category:
  productive, meetings, reading, distracting, idle, flagged or other (with AI scoring on, as your AI
  judged each minute, §2)
- your daily work notes, if you turned them on and haven't withdrawn them, marked when one was
  written more than two days late or corrected
- the rules that scored the intervals, the most recent ones if they changed during the period: your
  app lists, whether fake-activity detection was on, and the AI prompt in your scoring
  configuration, if it has one
- the fingerprints behind it: each interval's ledger hash, the head of the chain, the rules and
  prompt fingerprints, and the result of checking the signatures

**What it never shows, because it is never uploaded (§2):** your screen, window titles, URLs, what
you typed, mouse movement, your AI's reasoning text (only its hash travels), and your private daily
debrief (§1a).

**Uploaded, but not shown:** keystroke and click counts, and active and idle segment counts. They
are in every signed slot so the record can be checked, and the page does not display them.

**When new hours appear.** Each ten-minute interval is uploaded as soon as it closes:
`aggregate_slot` ([daemon.rs:1015](daemon/src/daemon.rs#L1015)) saves the slot, then calls
`sync_signed_slots` ([daemon.rs:1311](daemon/src/daemon.rs#L1311)). So a link whose period includes
today shows today's intervals shortly after they end. A team link waits for the day to end
([below](#if-you-join-a-team)). Nothing on the page says whether you are at
your machine right now, and nobody is alerted when you start, stop or go idle. Work notes are the
exception: each waits 12 hours on your machine before it uploads (§2).

**What else can reach them.**

- **A weekly summary email**, if you switch one on for a link: the address you choose gets that
  week's hours and notes by email, and can unsubscribe with one click.
- **A weekly report of a team's hours**, if you are on a team: tenby10 prepares it from your team
  links, using what they show plus when each interval reached tenby10, and everyone on the team gets
  the same report.
- **A weekly email to a team's client**, which the team page builds from your team links and your
  manager copies and sends: your active time and days worked that week, your link, and a line if
  any of those hours failed the signature check. The report's questions are not in it.

**What you keep.** You can revoke a link at any time, and it then shows only that it was withdrawn.
You can withdraw any work note, and it disappears from every link. Someone viewing a link can narrow
it to a shorter period, but never widen it.

### If you join a team

A manager can start a team pilot and send their team one invite link. Joining shares your hours, so
the invite page lists what it shares, and what nobody gets, before you accept.

- **One team link per computer.** Each computer you pair, before or after you join, gets its own
  team link, under the name you typed when you joined. Your manager can open it, and may send it to
  the team's client. You open the same link from your dashboard.
- **Three settings are fixed.** A team link starts the moment you joined. It shows complete days
  only, through the end of yesterday in your time zone, so nothing on it changes while you work.
  Focus averages are hidden. Everything else is the page described above, including your daily
  notes and how many intervals counted.
- **The team page.** Your manager's page lists people by name, with when each joined, how many
  computers they share, their active time and days worked this week and last, and their team links.
  It shows no focus figure, no team average and no ranking. Your dashboard shows you your own row,
  the same one your manager sees.
- **Leaving.** You can leave from your dashboard at any time, and your manager can remove you.
  Either way your team links stop showing hours at once, and say only that you are no longer on the
  team. When the pilot ends, they say that instead. Your records stay in your account, and the app's
  copy stays on your machine.
- **The app works the same.** Joining a team changes nothing the app records or sends (§2). The
  tenby10 cloud builds team links from the intervals your machine already uploads.

---

## How to verify

Run these from the `client/` directory. Each is designed to *fail loudly* if a claim is false.

```bash
# 1. No key content read: the ONLY KeyPress match must discard the value (`KeyPress(_)`).
#    Any match binding the key (e.g. `KeyPress(key)`) is a red flag to inspect.
grep -rn "KeyPress" daemon/src/

# 2. Full outbound-network inventory. Expect llm.rs (your BYOK provider) and sync.rs (tenby10 cloud
#    sync, only when enrolled). The dashboard font is inlined, so the dashboard makes no requests.
grep -rniE "reqwest|\.post\(|\.get\(|https?://" daemon/src/
#    The desktop shell adds three requests: the update check (§2 item 4), the usage report only if
#    you switch it on (§2 item 5), and feedback only when you press Send (§2 item 6). Expect hits in
#    update_check.rs (its URLs, its one `.get(` and its tests), usage_report.rs (the client and its
#    one `.post(`; its URL is built from the cloud base URL and `USAGE_PATH`), feedback.rs (the
#    client, its one `.post(` and the status codes it reads, and a test's; its URL is built from the
#    cloud base URL and `FEEDBACK_PATH`) and links.rs (the fixed addresses buttons open in your
#    browser, and its tests; no request); lib.rs shows only comments and a test's map lookup.
grep -rnE "reqwest|\.post\(|\.get\(|https://" desktop/src-tauri/src/

# 3. Every tenby10 endpoint the client can reach. §2 inventories exactly seven, five for sync
#    (item 1), the usage report (item 5) and feedback (item 6); this must print those seven and
#    nothing more. A path listed here
#    that §2 does not name means the egress inventory is incomplete — trust this output, not §2,
#    and please open an issue.
grep -rhoE "/api/v1/[a-z/]+" daemon/src/ desktop/src-tauri/src/ | sort -u
#    expect exactly: /api/v1/config  /api/v1/enroll  /api/v1/feedback  /api/v1/slots
#                    /api/v1/summaries  /api/v1/summaries/withdraw  /api/v1/usage

# 4. What the cloud sync actually sends: inspect the upload payloads. Expect five `json!` blocks —
#    enrollment, blob, slot, work note, withdrawal — carrying counts, category counts, hashes
#    (reasoning_hash, config_hash, prompt_hash), the config/prompt blob, signatures, and the work
#    note's own text. Nothing else.
grep -n "json!" daemon/src/sync.rs

# 5. The work note's text is the ONLY free-form string in any sync upload, and the only place where
#    anything derived from a window title travels to tenby10 (rows 4 and 9). (The feedback form
#    sends only what you type into it, and only when you press Send: §2 item 6.) Expect three lines:
#    `"summary_text": note.summary_text`; `llm_reasoning` wrapped in `sha256_hex_pub(...)`, never
#    bare; and the doc comment above it. Zero hits for active_window_title. Anything else is a leak.
grep -nE "summary_text|active_window_title|llm_reasoning" daemon/src/sync.rs

# 6. No screen-capture code exists anywhere in the client (ADR 0018) — expect zero hits.
#    Case-sensitive, and matching capture APIs only. A looser pattern also catches the display
#    sleep check and the Screen Recording *permission* preflight, neither of which reads a
#    pixel — §3 names all five lines and explains why they are there.
grep -rnE "CGDisplayCreateImage|CGWindowListCreateImage|CGDisplayStream|BitBlt|GetDIBits|screencapture|imageops" daemon/src/ desktop/src-tauri/src/

# 7. The scoring rules and their tests are all in these two files.
sed -n '114,167p' daemon/src/evaluator.rs  # classification priority order
cargo test                                 # rules + entropy + aggregation locked by tests

# 8. Secrets are NOT in config.json (G2). After enrolling, the file must contain
#    neither the private key nor the LLM API key value — they live in the keychain.
grep -E '"(private_key|llm_api_key)"\s*:\s*"[^"]+"' ~/.tenby10/config.json && \
  echo "LEAK: plaintext secret found" || echo "OK: no plaintext secret in config.json"
#    On macOS you can confirm the keychain entries exist:
security find-generic-password -s tenby10 -a private_key >/dev/null 2>&1 && echo "keychain: private_key present"

# 9. The usage report (§2 item 5) is built in one place. Expect three lines, all in
#    usage_report.rs: the struct, the signature of `build_report`, and its one literal.
grep -rnE "UsageReport \{" desktop/src-tauri/src/
#    Its fields: expect the seven of §2 item 5 and nothing else.
sed -n '/^pub struct UsageReport {/,/^}/p' desktop/src-tauri/src/usage_report.rs
#    The request and the Settings preview both take the body from `report_body` (the preview
#    shows it one field per line). Expect two lines: the request in usage_report.rs (`run`) and
#    the preview in lib.rs.
grep -rn "report_body(&gather_facts\|report_body(&facts)" desktop/src-tauri/src/
#    Off by default: expect two lines, the default config and the config made at pairing.
grep -n "share_usage_counts: false" daemon/src/config.rs

# 10. Feedback (§2 item 6) is built in one place and sent from one place, on a press. Expect three
#     lines, all in feedback.rs: the struct, the signature of `build_feedback`, and its one literal.
grep -rnE "Feedback \{" desktop/src-tauri/src/
#     Its fields: expect the six of §2 item 6 and nothing else (`use_for` is sent as `use`).
sed -n '/^pub struct Feedback {/,/^}/p' desktop/src-tauri/src/feedback.rs
#     The one request: expect one line.
grep -n "\.post(" desktop/src-tauri/src/feedback.rs
#     It is made only by the `send_feedback` command (expect one line, in lib.rs), and the window
#     calls that only from the form's Send (expect one line, in main.js).
grep -rn "feedback::send(" desktop/src-tauri/src/
grep -rn '"send_feedback"' desktop/src/
```

If any of these produce results that contradict the tables above, treat this guide as **out of date**
and trust the code.

### Verifying a downloaded build came from this repo

Every release artifact carries a [build provenance attestation](https://docs.github.com/actions/security-guides/using-artifact-attestations)
(Sigstore/SLSA), generated by the release workflow. It proves a given `.dmg`, `.msi`, or `.exe` was
built by *this* repository's workflow from a specific commit — so a file someone hands you, or a
mirror you did not download from, can be checked rather than trusted.

```bash
# Verify a downloaded artifact (needs the GitHub CLI, `gh auth login` once).
gh attestation verify tenby10_0.2.3_aarch64.dmg --repo pivotalpoint-io/tenby10
```

A pass prints the source commit and the workflow that produced the file; a tampered or
foreign-built file fails loudly.

**What this does and does not prove.** Provenance attests the artifact's **origin** — which repo,
which commit, which workflow built it. It says **nothing about the runtime behaviour** of the
resulting process: a faithfully-built artifact from an honest commit is still only as trustworthy
as the source you can read above. It is a supply-chain control, not a behavioural guarantee. See
§6 for the gaps that provenance does not close.

> Windows builds are **not yet code-signed** (SmartScreen will warn on first run). Until signing
> lands, provenance verification is the way to confirm a Windows download is genuine.

---

*Maintainers: keep this file honest. When you change what is captured, what leaves the machine, or a
scoring rule, update the relevant row here in the same PR. Adding an endpoint without touching §2 is
how this guide last went stale (#84) — command 3 in "How to verify" now catches that.*

*Last checked line-by-line against the code on 2026-08-19; §7 added and checked on 2026-09-15, and updated on 2026-09-16; §2 item 4 (update check) added on 2026-11-23; §2 item 5 (usage report) added on 2026-12-16; §2 item 6 (feedback) added on 2026-12-16; §5 (the data folder on Windows) updated on 2026-12-22.*
