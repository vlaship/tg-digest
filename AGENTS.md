# tg-digest

A Rust 2021 daemon. It reads a list of Telegram channels through MTProto, makes a
summary of the posts with the model from the config, and posts a digest back to
Telegram on a cron schedule. Normally it runs in a container with `serve`. You
control it with commands to a Telegram bot, and the bot sends you the digests.

How it works and how to use it are in [README.md](README.md).

## Communication Style
Enforce strict Controlled Technical Language across all responses:
- **English output:** Adhere to **ASD-STE100 (Simplified Technical English)**.
- **Russian output:** Adhere to **УТР (Упрощенный технический русский)** per **ГОСТ Р 58049-2017** («Перевод эксплуатационной документации на изделия авиационной техники с/на иностранные языки»).

**Strict constraints:** Use active voice, imperative mood for steps, and direct word order. Limit sentences to 20 words maximum. Maintain a 1:1 term-to-meaning ratio (zero synonyms). Eliminate nominalizations (отглагольные существительные), participial phrases (причастные/деепричастные обороты), and conversational filler.

## Project structure

| File | What it does |
|---|---|
| `src/main.rs` | CLI (`login` / `preview` [--dump] / `run --dry-run` / `serve`), scheduler, signals |
| `src/config.rs` | `config.toml` (all settings and secrets), themes, validation |
| `src/db.rs` | SQLite: channels with cursors per theme, journal of runs and delivered parts |
| `src/run.rs` | a trigger over the themes, one full run of a theme (collect, summarize, publish), the lock, recovery of undelivered runs |
| `src/cancel.rs` | safe shutdown on SIGTERM / Ctrl+C |
| `src/schedule.rs` | croner: next trigger, catch-up of missed slots |
| `src/telegram/client.rs` | connection, login, reading posts by cursor |
| `src/telegram/channels.rs` | finding a channel for `/add`, reading titles and usernames before each run |
| `src/telegram/publish.rs` | sending parts by `random_id`, delivery journal |
| `src/telegram/photos.rs` | photos for topics: download by the personal account, files in `/data/photos` until the run is done |
| `src/telegram/bot.rs` | the bot: login with the token, the chat with the owner, notifications |
| `src/telegram/commands.rs` | commands to the bot (`/add`, `/rm`, `/run`, `/status`, …), only from the owner |
| `src/models.rs` | the model catalog: each provider's model list and limits from its API, kept in `settings` |
| `src/summarize.rs` | model calls (HTTP APIs or `cli` agent presets), map-reduce |
| `src/merge.rs` | joining topics by number: the numbered list, the plan of the model, the join in the code |
| `src/digest.rs` | JSON schema of the answer, link checks, secret scan, Telegram-HTML rendering, splitting |
| `scripts/agents.sh` | install/update agent CLIs into the `/data` volume (`agents` entrypoint) |
| `Dockerfile`, `compose.yaml` | image and run; all state is in the `/data` volume |

- `config.example.toml` is the config template.
- `.agents/skills/tg-digest/` is the guide for running and debugging the service.
- `target/` is build output, `out/` has generated previews, `data/` is the local
  volume. None of them are committed.

## Commands

- `cargo build --release` — build the release binary. On Windows you need the MSVC build tools.
- `cargo fmt`, `cargo clippy --all-targets`, `cargo test` — format, lint, unit tests.
- `Copy-Item config.example.toml config.toml` — create a local config in PowerShell.
- `cargo run -- --config config.toml login` — log in to the Telegram account.
- `cargo run -- --config config.toml preview` — see the collected posts, no Anthropic call.
- `cargo run -- --config config.toml preview --theme dev --dump` — same, and write `out/posts-dev.md` (raw posts via `format_posts`, no LLM, cursors untouched). Optional `--out path.md`.
- `cargo run -- --config config.toml run --dry-run` — make `out/digest.html` with Anthropic, post nothing.
- `cargo run -- --config config.toml serve` — run the scheduler and the command listener.
- `docker compose run --rm -it tg-digest login`, then `docker compose up -d --build` — the normal deploy.
- `make update` — pull the CI image, start it, follow the logs; `make restart` —
  restart the container, follow the logs. Also `stop`, `logs`, `cfg` and
  `update-agents`. Short names: `make u`, `r`, `s`, `l`, `c`, `t`.

The CLI default paths point to `/data`, the container volume. When you run
locally, pass `--config` and set `data_dir` (for example `"data"`). The database
and both sessions are file names inside it (`db_file`, `session_file`); without
them the names are `digest.db`, `tg.session` and `bot.session`.

**Check before every commit:** `cargo fmt && cargo clippy --all-targets && cargo test`.

## Language

All text in the repository is in simple English (level B1): docs, comments, log
messages, bot replies, and the default prompts. Use short sentences and common
words.

## Rules

**Secrets.** `config.toml` and `tg.session` are in `.gitignore` and must stay
there. `tg.session` gives full access to the Telegram account — it is not "just a
cache". CLI login files under `/data` (for example `.claude`, `.codex`,
`.local/share/opencode`) give access to the subscription; keep them out of git
the same way. Only `config.example.toml` goes into the repository. All settings, the
secrets too, come only from `config.toml` (in a container: `data/config.toml`,
mounted as `/data`); there are no environment overrides. When you add a setting,
add it to the example too. When you add a module, add it to the table above.
Never commit runtime state.

**The channel list lives only in the database.** It is managed with `/add` and
`/rm` sent to the bot. There is no Telegram folder, no `[[channels]]` in the
config, and no sync step. Titles and usernames are read again before every run
(`refresh_channels`, one `channels.getChannels` call); this never changes the
list. Otherwise a renamed channel would stay in the digest forever with an old
link.

**Themes are independent digests.** A theme is a `[[themes]]` block in the
config: a tag (one word), a title, a system prompt and, if set, its own
`destination`. At least one block is needed; `[prompts]` has only what the themes
share (`user_template`, `map_system`). On a trigger the themes run one after another in the config order,
like separate instances: each has its own channel rows (`channels` key is
`(theme, id)`), cursors, runs, last digest topics and `/reread` window. A channel can be in several
themes, and then its news is in each digest. An error or an undelivered run in
one theme never blocks another. Each theme has its own `cron`. Shared: the time
zone, catch-up and start flags, the model, the lock, the sessions. Commands take
the tag as the first word (`/add dev @channel`, `/run dev`); `/add` without a
tag uses the first theme. An old database gets the `theme` columns on start, and
its rows go to the first theme.

**Two Telegram clients, two jobs.** The personal account (`[telegram.app]`,
`tg.session`) only reads: it collects posts, resolves `/add`, refreshes names. A
bot cannot do that — it reads only channels where it is an admin. The bot
(`[telegram.bot]`, `bot.session`, logs in with the token on start) only talks: it takes
commands, replies, and sends digests and notifications. The bot accepts commands
only from the owner (the personal account); everyone else is ignored (logged with
the user id). There is one user: digests and notifications go only to the owner
(or digests to the channel in `destination`). A
bot can write to a user only after the user wrote to it, so the owner sends
`/start` once; the chat is then kept in `bot.session`.

**grammers 0.10.** The crate is pre-1.0, and its API changed a lot after 0.7–0.9.
You connect through `SenderPool`: `runner` runs as a separate task, `Client::new`
takes `handle`, updates come from `pool.updates`. The session is
`SqliteSession::open`, not a file session. Check signatures at
<https://docs.rs/grammers-client/0.10.0/>. Do not trust memory or examples from
search — almost all of them use the old API.

**Model providers.** `[providers.<provider>]` has the key and shared settings. No model id is written in the code, and models do not have to be in the config: the limits (input, output, strict JSON schema) come from the provider's model list (`models.rs`, read once a day, kept in `settings`). `[providers.<provider>.models."<model id>"]` only changes a setting by hand; the order is model table, model list, provider table, defaults. A model the provider does not have is refused at `/model`, not found as a 404 in a run. A provider is `anthropic`, `gemini`, `openrouter`, `openai` or `cli`. OpenAI uses the chat format of OpenRouter, but with `max_completion_tokens`, a strict schema, and `reasoning_effort` only when `effort` is set. `model` and `fallback` name models as `provider/model id` (only the first `/` splits, OpenRouter ids have their own). When the model is overloaded (5xx after the retries) or its limit is used up, the bot tells the owner in plain words and offers `/fallback` (the next model in `fallback`). A `/run` gets this text as the reply, not as a second message. Nothing switches by itself. The choice is kept in the `settings` table (`/model`), so the config value is only the default.

The `cli` provider is the exception. It runs an agent CLI by subscription
(`[providers.cli.presets.<preset>]`, model `cli/<preset>/<model>`). It has
no key and no model list from an API: the preset gives the command and the
limits, and `allowed_models` (if set) is the list for `/model`. Every
enabled preset must turn off all tools of the CLI, MCP tools too; a
read-only mode is not enough. A CLI that cannot do this stays commented
out in `config.example.toml`, with a WARNING.

**Anthropic API.** The model id comes from the config as it is. Do not add a date
suffix. On `claude-opus-5` thinking is on by default — do not send `thinking`,
`budget_tokens` or `temperature` (you get 400). For structured output use
`output_config.format` with `type: "json_schema"`. Every object in the schema must
have `additionalProperties: false`.

**Never cut the input silently.** Input bigger than `LARGE_INPUT_CHARS` goes to
map-reduce (`summarize.rs`):

- The input is split into parts. Each part is condensed by its own request. Then
  the parts are merged with the system prompt of the theme and `MERGE_RULES`. The
  parts are filtered already, so a merge step only joins topics about the same
  event and must not filter again. The log has the number of topics before and
  after (`topics merged`), and a warning when more than a quarter is lost.
- Parts are split by channel. A channel is split only if it alone does not fit
  the budget.
- If the summaries together are bigger than the part budget (`max_input_chars / 2`),
  or if the final answer is cut at `max_tokens`, they are merged in extra rounds
  (up to `MAX_REDUCE_STAGES`) before the final request. A group of one summary is
  kept without a new request.
- When the summaries cannot be merged in one final answer (too long, cut at
  `max_tokens`, or squeezed into too few topics), the topics are joined by number
  (`join_partials`, `merge.rs`). The model gets one short line for each topic and
  the stories of the last digest. It answers only with numbers: `repeats`, `lists`
  and `old`. The code joins the topics and keeps all links. For repeats the longest
  text stays, for lists all texts stay. A group of more than `MAX_REPEATS` topics
  is ignored. If this step fails too, the summaries are kept as they are, with a
  warning in the log: repeats are better than losing the paid work.
- Before the final request, the whole prompt is checked (`ensure_fits`). If it
  does not fit, the run fails with a clear error. It does not send a bad request
  and does not drop topics. The cursors do not move, so the posts go into the next
  run.
- Post links must survive the map step. Otherwise the final step has nothing to
  put in `sources`, and everything fails the check.
- The input can fit the context window while the answer does not fit `max_tokens`
  (with a thinking model the thinking counts too). Then the one-request path does
  not fail the run: it logs a warning and asks again through map-reduce, with parts
  of at most half of the input it just sent. A map part or a reduce group whose
  answer is cut is split in two and asked again; only a part of one post (or one
  summary) fails the run. A model with a window of a million
  tokens needs `max_input_chars` in the config, or the first request is always the
  whole feed.
- A CLI can cut a long prompt without an error (`agy`). `max_prompt_bytes` of the
  preset is the limit for the whole prompt, in bytes. `fit_previous` shortens each
  story of the last digest (all stories stay, with a warning in the log).
  `prompt_limits` gives the rest of the bytes to the posts, and a bigger input goes
  to map-reduce. `run_cli` refuses a prompt that is still too big.
- `max_posts_per_channel` is a safety limit. A channel that hits it is removed
  from the run completely, and its cursor does not move.

**No story twice in a row.** Each run saves its topics (`runs.digest_topics`). The
next run adds the topics of the last delivered digest to the system prompt and asks
the model not to repeat them, only to write what is really new. In map-reduce only the
final request (or the step that joins by number) gets this list, not the parts: it can be 50k characters.

**A link to a post with a video has the mark 🎬.** The flag comes from the Telegram
post (`has_video`), not from the model: `drop_foreign_sources` copies it to the
source. A GIF does not count. In an album, one video is enough.

**Topics share a message.** Topics without photos are joined in one message up to
the length limit (`with_photos` in `run.rs`, `join_message` in `digest.rs`). The
title, a topic with photos and a topic longer than the limit have their own
messages. A topic with photos does not close the open message, so the order can
change a little. Only `telegram.max_photo_topics` topics get photos, the ones with
the most sources (`photo_topics` in `digest.rs`): the order of the digest is not
always the order of importance.

**A repost is marked with its source.** Without the "repost from: …" label the
model sees a repost and its original as two news items and does not merge them.

**Cursors move in one transaction with the `ok` or `empty` status.** Until then
they are stored in `runs.cursors` and do not change what is read. So a failed
publish does not "eat" posts that nobody saw. An empty run is also a success: the
posts were read.

**Resend only with the saved `random_id`.** It is created once, when a part is
written to the journal. `RANDOM_ID_DUPLICATE` means "delivered", not an error.
Telegram does not document how long it remembers `random_id`, so after
`publish_retry_window_hours` the daemon does not retry by itself. The owner
decides (`/resume`).

**Order for checking changes.** First `preview` (no tokens), then `run --dry-run`
(nothing is posted), then the daemon with `destination = "bot"` and `/run` to
the bot. Posting to a real channel is the last step. The CLI has no run
that posts: only the daemon posts (cron or `/run`). Otherwise two processes on one
database would post two digests. Do not run `login`, `preview` or `run --dry-run`
while the daemon holds `tg.session`. A second connection gets `AUTH_KEY_DUPLICATED`
and the login is dead until `login` is run again. Those commands refuse to connect
when the daemon is already using the session.

## Build problems we already hit

**`Cargo.lock` is committed.** `grammers-crypto` needs `glass_pumpkin = "2.0.0-rc0"`.
But semver rules for pre-releases let cargo take `2.0.0-rc1`. That version changed
the API (`safe_prime::check` now returns `Result`) and moved `num-bigint` to 0.5, so
the build fails inside the dependency. The version is pinned in the lock file:

```
cargo update -p glass_pumpkin --precise 2.0.0-rc0
```

If the build suddenly breaks in `grammers-crypto` after `cargo update`, this is
the reason.

**The `html` and `parse_invite_link` features of grammers-client are turned on
explicitly.** `InputMessage::html()` is behind `#[cfg(feature = "html")]`, and
`Client::accept_invite_link` is behind `parse_invite_link`. Neither is in
`default`. Without them you get the error "no method named `html`".

**Use the same `libsql` that `grammers-session` uses** (0.9,
`default-features = false`, feature `core`). Otherwise a second SQLite gets into
the binary.

## Code style

Use rustfmt defaults with four-space indentation. Use `snake_case` for modules and
functions, `PascalCase` for types, and `SCREAMING_SNAKE_CASE` for constants. Follow
the existing `anyhow` error context and `tracing` logging patterns.

## Commits and pull requests

`main` is protected: no direct pushes, no force pushes. Every change goes through a
branch and a pull request, and the `check` (cargo) job must
pass before the merge.

Write short commit subjects in the imperative mood. A PR should explain the change,
related issues, the effect on the config, and how you checked it. For rendering
changes, add sample output.

CI has three workflows:

- `.github/workflows/cargo.yml` — on every push:
  `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo build --release`, all with `--locked`. On `main` it runs to save the
  build cache: only `main` saves it, branches read it. So a new branch does not
  build everything from zero.
- `.github/workflows/docker.yml` — a push to `main` builds and
  publishes one image to `ghcr.io/vlaship/tg-digest`, tagged `latest` and with the
  UTC build time (`20261103-041200`). The same time is built into the binary as the
  version (`/status`). There are no `v*` tags. Pull requests do not run this
  workflow. On any other branch it runs only by hand (Actions → docker → Run
  workflow); a manual run only builds, unless you tick "publish".
- `.github/workflows/audit.yml` — `cargo audit` on `Cargo.lock`: once a week,
  and on a push that changes `Cargo.lock`. It is not a required check, so a new
  advisory does not block pull requests. When it fails, update the crate in a
  new branch.

CI costs money: push only when the owner asks, and test locally first
(`docker compose up -d --build`).
