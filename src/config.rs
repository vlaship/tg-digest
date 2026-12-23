//! Loading `config.toml`: secrets, schedule, prompts, limits — everything comes from
//! this one file (in a container: `/data/config.toml`).
//!
//! There is no channel list here: it lives only in the database (`db.rs`) and is
//! managed with `/add` and `/rm` sent to the bot.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::models::Entry;

#[derive(Debug, Deserialize)]
pub struct Config {
    pub schedule: Schedule,
    pub telegram: Telegram,
    /// Which model writes the digest, as `provider/model` from `[providers]`, for
    /// example "anthropic/claude-haiku-5-5". `/model` in the bot changes it; this is the default.
    pub model: String,
    /// Where to switch when the model is overloaded or its limit is used up, in this
    /// order. The bot asks the owner first (`/fallback`); nothing switches by itself.
    #[serde(default)]
    pub fallback: Vec<String>,
    /// Model providers with their keys and models: `[providers.<provider>]` and
    /// `[providers.<provider>.models.<name>]`. A model table is needed only to change
    /// a setting: the limits come from the provider's own model list.
    #[serde(default)]
    pub providers: BTreeMap<String, Provider>,
    pub prompts: PromptsConfig,
    /// `[[themes]]`: independent digests, each with its own channels, title and
    /// system prompt. They run one after another, in this order. At least one is
    /// needed.
    #[serde(default)]
    pub themes: Vec<ThemeConfig>,
    /// The folder with all state: the database and both sessions. In a container
    /// it is the `/data` volume.
    #[serde(default = "default_data_dir")]
    pub data_dir: String,
    /// Database file: a name inside `data_dir`. After `load` it is the full path.
    #[serde(default = "default_db_file")]
    pub db_file: String,
}

/// `[telegram.bot]`: the bot you talk to. It reads no channels (a bot cannot), it only
/// talks to the owner and posts. Reading is done by the personal account (`[telegram.app]`).
#[derive(Debug, Deserialize)]
pub struct Bot {
    /// Token from @BotFather.
    #[serde(default)]
    pub token: String,
    /// The bot session (SQLite): a name inside `data_dir`, the full path after
    /// `load`. It is created on the first start, no login needed.
    #[serde(default = "default_bot_session_file")]
    pub session_file: String,
}

impl Default for Bot {
    fn default() -> Self {
        Self {
            token: String::new(),
            session_file: default_bot_session_file(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct Schedule {
    /// Old key: cron now lives on each `[[themes]]` block. Kept only to give a
    /// clear error when an old config still has it.
    #[serde(default)]
    cron: Option<String>,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    #[serde(default)]
    pub catch_up: bool,
    #[serde(default)]
    pub run_on_start: bool,
}

/// `[telegram.app]`: the personal account and the Telegram app keys. The account
/// only reads: it collects posts, resolves `/add`, refreshes names. The bot logs in
/// with the same `api_id` and `api_hash`.
#[derive(Debug, Deserialize)]
pub struct App {
    #[serde(default)]
    pub api_id: i32,
    #[serde(default)]
    pub api_hash: String,
    #[serde(default)]
    pub phone: String,
    /// The account session (SQLite): a name inside `data_dir`, the full path
    /// after `load`.
    #[serde(default = "default_session_file")]
    pub session_file: String,
}

impl Default for App {
    fn default() -> Self {
        Self {
            api_id: 0,
            api_hash: String::new(),
            phone: String::new(),
            session_file: default_session_file(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct Telegram {
    #[serde(default)]
    pub app: App,
    /// The bot you talk to: commands, replies, digests, notifications.
    #[serde(default)]
    pub bot: Bot,
    /// Where the bot posts the digest: `"bot"` — the chat with the bot (`"me"` means the
    /// same, for old configs), or `"@channel"` where the bot is an admin.
    #[serde(default = "default_destination")]
    pub destination: String,
    #[serde(default = "default_lookback_hours")]
    pub lookback_hours: i64,
    /// A safety limit against reading the whole history, **not** a digest cut: a channel
    /// that hits the limit is excluded from the run completely and its cursor does not move.
    #[serde(default = "default_max_posts")]
    pub max_posts_per_channel: usize,
    #[serde(default = "default_min_post_chars")]
    pub min_post_chars: usize,
    #[serde(default = "default_pause_ms")]
    pub pause_between_channels_ms: u64,
    /// How many channels are read at the same time.
    #[serde(default = "default_parallel_channels")]
    pub parallel_channels: usize,
    /// After a delivered (or empty) run, mark the read posts as read in Telegram, so
    /// the channels do not keep unread counters for news the digest already told.
    #[serde(default = "default_true")]
    pub mark_read: bool,
    /// For how many hours the daemon itself retries an undelivered digest. After this
    /// window the retry is manual only (`/resume`).
    #[serde(default = "default_publish_retry_window_hours")]
    pub publish_retry_window_hours: i64,
}

/// Characters per token, times ten. Russian text is about 2.5–3, so 1.8 leaves room
/// for the prompt and for text with many links.
const CHARS_PER_TOKEN_X10: u64 = 18;

/// The API a provider speaks. The provider name in the config says which one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Anthropic,
    /// Google Gemini API. The key is from Google AI Studio: a Gemini app
    /// subscription (Google AI Pro / Ultra) does not give API access.
    Gemini,
    /// One key for many models, free ones too (ids end with `:free`). The model must
    /// support `response_format`; without a strict JSON schema we ask for a JSON object.
    OpenRouter,
    /// OpenAI API (`platform.openai.com`), paid per use. A ChatGPT subscription gives
    /// no API access.
    OpenAI,
    /// An agent CLI by subscription: no HTTP API key. The command lives in
    /// `[providers.cli.presets.<preset>]`.
    Cli,
}

/// All model providers the service knows, as they are written in the config.
pub const PROVIDERS: [&str; 5] = ["anthropic", "gemini", "openrouter", "openai", "cli"];

/// Flags that auto-approve tools. A preset with any of them is refused at start.
const DANGEROUS_CLI_FLAGS: &[&str] = &[
    "--auto",
    "--yolo",
    "--force",
    "--full-auto",
    "--dangerously-skip-permissions",
    "--allow-dangerously-skip-permissions",
    "--dangerously-bypass-approvals-and-sandbox",
];

impl ProviderKind {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "anthropic" => Some(Self::Anthropic),
            "gemini" => Some(Self::Gemini),
            "openrouter" => Some(Self::OpenRouter),
            "openai" => Some(Self::OpenAI),
            "cli" => Some(Self::Cli),
            _ => None,
        }
    }

    /// For logs and messages to the owner.
    pub fn api_name(self) -> &'static str {
        match self {
            Self::Anthropic => "Anthropic",
            Self::Gemini => "Gemini",
            Self::OpenRouter => "OpenRouter",
            Self::OpenAI => "OpenAI",
            Self::Cli => "CLI",
        }
    }

    fn default_api_url(self) -> &'static str {
        match self {
            Self::Anthropic => "https://api.anthropic.com/v1/messages",
            // `{model}` is replaced with the model id.
            Self::Gemini => {
                "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"
            }
            Self::OpenRouter => "https://openrouter.ai/api/v1/chat/completions",
            Self::OpenAI => "https://api.openai.com/v1/chat/completions",
            // Not used: the cli provider has no HTTP API.
            Self::Cli => "",
        }
    }

    /// Also the most we ask for, even if the model allows more. Anthropic: thinking
    /// with `effort = "high"` uses the same limit as the answer, and 16000 was cut on
    /// 156k characters of input; only the used tokens are billed. Others: a digest is
    /// never that long, and some OpenRouter hosts reserve the whole `max_tokens`.
    /// For `cli` the value only feeds map-reduce budget math; it is not passed to the CLI.
    fn default_max_tokens(self) -> u32 {
        match self {
            Self::Anthropic => 64000,
            _ => 32000,
        }
    }

    /// Many OpenRouter models have a context of 128k tokens or less.
    /// For `cli`, `validate` requires `max_input_chars` on the preset; this default
    /// is unused.
    fn default_max_input_chars(self) -> usize {
        match self {
            Self::OpenRouter => 200_000,
            _ => 400_000,
        }
    }

    fn key_url(self) -> &'static str {
        match self {
            Self::Anthropic => "https://console.anthropic.com/settings/keys",
            Self::Gemini => "https://aistudio.google.com/apikey",
            Self::OpenRouter => "https://openrouter.ai/keys",
            Self::OpenAI => "https://platform.openai.com/api-keys",
            // `provider_access` for cli does not check a key.
            Self::Cli => "",
        }
    }
}

/// How the CLI writes its answer on stdout.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CliOutput {
    #[default]
    Json,
    Events,
}

/// One CLI preset: the command, how to read the answer, and the limits.
#[derive(Debug, Clone, Deserialize)]
pub struct CliPreset {
    pub command: Vec<String>,
    /// Appended only when the model key names a CLI model (`cli/<preset>/<model>`).
    #[serde(default)]
    pub model_args: Vec<String>,
    /// Extra argv after `model_args` when the CLI wants a stdin marker (often `"-"`).
    #[serde(default)]
    pub stdin_arg: Option<String>,
    /// Optional single-line JSON template written to stdin instead of raw text.
    /// `{prompt}` is replaced with the prompt encoded as a JSON string, then `\n`.
    #[serde(default)]
    pub stdin_json: Option<String>,
    /// The CLI cuts a longer prompt without an error. The whole prompt (system
    /// prompt, posts, schema) is kept under this size. Bytes, not characters: a
    /// Cyrillic letter is two bytes.
    #[serde(default)]
    pub max_prompt_bytes: Option<usize>,
    /// When set, `/model` and config checks refuse any other CLI model.
    #[serde(default)]
    pub allowed_models: Option<Vec<String>>,
    #[serde(default)]
    pub output: CliOutput,
    /// JSON pointer to the answer (object or string). Not set: the whole stdout.
    #[serde(default)]
    pub answer: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_text: Option<String>,
    #[serde(default)]
    pub input_tokens: Option<String>,
    #[serde(default)]
    pub output_tokens: Option<String>,
    #[serde(default)]
    pub event_type: Option<String>,
    /// Value matched against `event_type` for answer lines (`events` output).
    #[serde(default)]
    pub answer_event: Option<String>,
    #[serde(default)]
    pub usage_event: Option<String>,
    #[serde(default)]
    pub error_event: Option<String>,
    /// Login command shown to the owner; never run by the daemon.
    #[serde(default)]
    pub login: Option<String>,
    /// Env vars for the CLI process only.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(flatten)]
    pub settings: ModelSettings,
    /// Per-model overrides of the preset settings.
    #[serde(default)]
    pub models: BTreeMap<String, ModelSettings>,
}

/// Which preset (and optional CLI model) a `cli/...` key selected.
#[derive(Debug, Clone)]
pub struct CliCall {
    pub preset: String,
    pub model: Option<String>,
    /// Full preset: the command and how to read the answer.
    pub config: CliPreset,
}

/// Split the rest of a `cli/<rest>` key into preset and optional model.
/// Only the first `/` in `rest` splits; further slashes stay in the model id.
pub fn split_cli_key(rest: &str) -> (&str, Option<&str>) {
    match rest.split_once('/') {
        Some((preset, model)) => (preset, Some(model)),
        None => (rest, None),
    }
}

/// One provider: its key, the settings shared by its models, and the models.
#[derive(Debug, Deserialize)]
pub struct Provider {
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub api_url: Option<String>,
    #[serde(flatten)]
    pub settings: ModelSettings,
    #[serde(default)]
    pub models: BTreeMap<String, Model>,
    /// CLI presets (`[providers.cli.presets.<name>]`). Empty for HTTP providers.
    #[serde(default)]
    pub presets: BTreeMap<String, CliPreset>,
}

/// One model of a provider. Settings not set here come from the provider.
#[derive(Debug, Default, Deserialize)]
pub struct Model {
    /// The model id in the provider API, as it is (no date suffix is added). Not
    /// set: the model name from the config is the id.
    #[serde(default)]
    pub id: Option<String>,
    #[serde(flatten)]
    pub settings: ModelSettings,
}

/// Settings that a model can have, or take from its provider.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct ModelSettings {
    pub max_tokens: Option<u32>,
    /// Above this the input is condensed in parts (map-reduce).
    pub max_input_chars: Option<usize>,
    pub request_timeout_secs: Option<u64>,
    /// Anthropic: low | medium | high | xhigh | max. OpenAI: sent as `reasoning_effort`
    /// (none | minimal | low | medium | high), only when it is set.
    pub effort: Option<String>,
    /// OpenRouter only: let the model think before it answers.
    pub reasoning: Option<bool>,
    /// OpenRouter only: how to choose the host of the model: price | throughput |
    /// latency. Not set: OpenRouter balances price and uptime.
    pub sort: Option<String>,
    /// OpenRouter only: hosts that never get the request, by name ("Relace").
    pub ignore: Option<Vec<String>>,
    /// OpenRouter only: only hosts that run the model in one of these forms
    /// ("fp8", "bf16"). A strongly compressed model (fp4) can answer with nothing.
    pub quantizations: Option<Vec<String>>,
}

/// A model with all its settings in one place: what one run uses.
#[derive(Debug, Clone)]
pub struct ModelSpec {
    /// `provider/model`, as in the config and in `/model`.
    pub key: String,
    pub kind: ProviderKind,
    pub api_key: String,
    pub api_url: String,
    pub id: String,
    pub max_tokens: u32,
    pub max_input_chars: usize,
    pub request_timeout_secs: u64,
    pub effort: String,
    /// `effort` as the config has it, without the default: OpenAI gets
    /// `reasoning_effort` only when it is set, a model that does not think rejects it.
    pub effort_set: Option<String>,
    pub reasoning: bool,
    /// OpenRouter: the model can think. Then `reasoning = false` is sent as
    /// `enabled: false`: some models think by default.
    pub can_reason: bool,
    /// OpenRouter: reasoning cannot be turned off (`enabled: false` gives 400).
    pub reasoning_mandatory: bool,
    pub sort: Option<String>,
    pub ignore: Vec<String>,
    pub quantizations: Vec<String>,
    /// The model takes a strict JSON schema. When not, OpenRouter is asked for a JSON object.
    pub json_schema: bool,
    /// Set only for `cli/<preset>` / `cli/<preset>/<model>`.
    pub cli: Option<CliCall>,
}

/// One `[[themes]]` block.
#[derive(Debug, Clone, Deserialize)]
pub struct ThemeConfig {
    /// One word that names the theme in commands: `/add dev @channel`.
    pub tag: String,
    /// Digest title; `{{date}}` and `{{time}}` are in the time zone from `[schedule]`.
    pub title: String,
    /// System prompt of the theme.
    pub system: String,
    /// Cron for this theme (5 fields). Needed.
    pub cron: String,
    /// Where the digest of this theme goes: `"bot"` or `"@channel"`. Not set:
    /// `telegram.destination`.
    #[serde(default)]
    pub destination: Option<String>,
}

/// A theme with everything one run needs: `prompts` already has the system prompt
/// and the title of this theme.
#[derive(Debug, Clone)]
pub struct Theme {
    pub tag: String,
    pub prompts: Prompts,
    /// Cron expression for this theme.
    pub cron: String,
    /// `"bot"` (or `"me"`, for old configs), or `"@channel"`.
    pub destination: String,
}

impl Theme {
    /// The digest goes to the chat with the bot, where the owner can send commands.
    pub fn to_bot(&self) -> bool {
        matches!(self.destination.as_str(), "bot" | "me")
    }
}

/// `[prompts]`: what all themes share. The system prompt and the title are in
/// each `[[themes]]` block.
#[derive(Debug, Clone, Deserialize)]
pub struct PromptsConfig {
    pub user_template: String,
    /// Instruction for the map step, when the input does not fit in one request.
    /// Not set — `summarize::DEFAULT_MAP_SYSTEM` is used.
    #[serde(default)]
    pub map_system: Option<String>,
    /// Old keys, from before themes. They are read only to say where they moved.
    #[serde(default)]
    system: Option<String>,
    #[serde(default)]
    digest_title: Option<String>,
}

/// The prompts of one theme: what a run gives to the model.
#[derive(Debug, Clone)]
pub struct Prompts {
    pub system: String,
    pub user_template: String,
    pub map_system: Option<String>,
    /// Digest title of the theme.
    pub digest_title: String,
    /// The stories of the last digest, one per line (`run::with_previous_topics`).
    /// Empty: there are none. They are not in `system`: the map step must not get
    /// them, or a long list is paid for with every part.
    pub previous_topics: String,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).with_context(|| {
            format!(
                "could not read {}. Copy config.example.toml to config.toml and fill it in",
                path.display()
            )
        })?;

        let mut cfg: Config =
            toml::from_str(&raw).with_context(|| format!("{} — invalid TOML", path.display()))?;

        cfg.telegram.app.phone = normalize_phone(&cfg.telegram.app.phone);
        cfg.validate()?;
        // From here on the three files are full paths: the rest of the code does
        // not know about `data_dir`.
        cfg.db_file = in_dir(&cfg.data_dir, &cfg.db_file);
        cfg.telegram.app.session_file = in_dir(&cfg.data_dir, &cfg.telegram.app.session_file);
        cfg.telegram.bot.session_file = in_dir(&cfg.data_dir, &cfg.telegram.bot.session_file);
        Ok(cfg)
    }

    /// The themes in the order they run. `validate` makes sure there is at least one.
    pub fn themes(&self) -> Vec<Theme> {
        self.themes
            .iter()
            .map(|t| Theme {
                tag: t.tag.clone(),
                prompts: Prompts {
                    system: t.system.clone(),
                    user_template: self.prompts.user_template.clone(),
                    map_system: self.prompts.map_system.clone(),
                    digest_title: t.title.clone(),
                    previous_topics: String::new(),
                },
                cron: t.cron.clone(),
                destination: t
                    .destination
                    .clone()
                    .unwrap_or_else(|| self.telegram.destination.clone()),
            })
            .collect()
    }

    /// The theme with this tag; the case of the letters does not matter.
    pub fn theme(&self, tag: &str) -> Option<Theme> {
        self.themes()
            .into_iter()
            .find(|t| t.tag.eq_ignore_ascii_case(tag))
    }

    /// The provider API and its key. Fails with a clear message if the provider is
    /// unknown, not in the config, or has no key. For `cli` the key may be empty.
    pub fn provider_access(&self, provider_name: &str) -> Result<(ProviderKind, String)> {
        let kind = ProviderKind::from_name(provider_name).with_context(|| {
            format!("unknown provider {provider_name:?}, it must be one of {PROVIDERS:?}")
        })?;
        let provider = self
            .providers
            .get(provider_name)
            .with_context(|| format!("there is no [providers.{provider_name}]"))?;
        if kind != ProviderKind::Cli && provider.api_key.is_empty() {
            bail!(
                "providers.{provider_name}.api_key is not set (get it at {})",
                kind.key_url()
            );
        }
        Ok((kind, provider.api_key.clone()))
    }

    /// The provider and the model id in its API for `provider/model`. Only the first
    /// `/` splits: OpenRouter ids have their own (`openrouter/google/gemma-4-31b-it:free`).
    /// For `cli`, the id is `<preset>` or `<preset>/<model>` as written.
    pub fn model_id(&self, key: &str) -> Result<(String, String)> {
        let (provider_name, rest) = key.split_once('/').with_context(|| {
            format!("{key:?}: write the model as provider/model, for example anthropic/claude-haiku-5-5")
        })?;
        self.provider_access(provider_name)
            .with_context(|| key.to_string())?;
        if provider_name == "cli" {
            let (preset, model) = split_cli_key(rest);
            let provider = &self.providers["cli"];
            let preset_cfg = provider
                .presets
                .get(preset)
                .with_context(|| format!("there is no [providers.cli.presets.{preset}]"))?;
            if let Some(model) = model {
                if model.is_empty() {
                    bail!("{key:?}: model after the preset must not be empty");
                }
                if preset_cfg.model_args.is_empty() {
                    bail!(
                        "{key:?}: preset {preset:?} has empty model_args, so it cannot take a model"
                    );
                }
                if let Some(allowed) = &preset_cfg.allowed_models {
                    if !allowed.iter().any(|m| m == model) {
                        bail!(
                            "{key:?}: model {model:?} is not in allowed_models of preset {preset}"
                        );
                    }
                }
            }
            return Ok((provider_name.to_string(), rest.to_string()));
        }
        let id = self.providers[provider_name]
            .models
            .get(rest)
            .and_then(|m| m.id.clone())
            .unwrap_or_else(|| rest.to_string());
        Ok((provider_name.to_string(), id))
    }

    /// A model with all its settings. Each setting comes from the first place that
    /// has it: the model table in the config, the provider list (`entry`, see
    /// `models.rs`), the provider table in the config, the defaults.
    /// For `cli`: model table in the preset, the preset, `[providers.cli]`, defaults.
    /// `entry` is always unused for `cli`.
    pub fn model(&self, key: &str, entry: Option<&Entry>) -> Result<ModelSpec> {
        let (provider_name, id) = self.model_id(key)?;
        let (kind, api_key) = self.provider_access(&provider_name)?;
        let provider = &self.providers[&provider_name];

        if kind == ProviderKind::Cli {
            let (preset_name, cli_model) = {
                let (p, m) = split_cli_key(&id);
                (p.to_string(), m.map(str::to_string))
            };
            let preset = &provider.presets[&preset_name];
            let none = ModelSettings::default();
            let m = cli_model
                .as_deref()
                .and_then(|name| preset.models.get(name))
                .unwrap_or(&none);
            let pre = &preset.settings;
            let p = &provider.settings;
            let max_tokens = m
                .max_tokens
                .or(pre.max_tokens)
                .or(p.max_tokens)
                .unwrap_or_else(|| kind.default_max_tokens());
            let max_input_chars = m
                .max_input_chars
                .or(pre.max_input_chars)
                .or(p.max_input_chars)
                .unwrap_or_else(|| kind.default_max_input_chars());
            let call = CliCall {
                preset: preset_name,
                model: cli_model,
                config: preset.clone(),
            };
            return Ok(ModelSpec {
                key: key.to_string(),
                kind,
                api_key,
                api_url: String::new(),
                id,
                max_tokens,
                max_input_chars,
                request_timeout_secs: m
                    .request_timeout_secs
                    .or(pre.request_timeout_secs)
                    .or(p.request_timeout_secs)
                    .unwrap_or(600),
                effort: m
                    .effort
                    .clone()
                    .or_else(|| pre.effort.clone())
                    .or_else(|| p.effort.clone())
                    .unwrap_or_else(|| "high".into()),
                effort_set: m
                    .effort
                    .clone()
                    .or_else(|| pre.effort.clone())
                    .or_else(|| p.effort.clone()),
                reasoning: false,
                can_reason: false,
                reasoning_mandatory: false,
                sort: None,
                ignore: Vec::new(),
                quantizations: Vec::new(),
                json_schema: true,
                cli: Some(call),
            });
        }

        let model_name = &key[provider_name.len() + 1..];
        let none = ModelSettings::default();
        let m = provider
            .models
            .get(model_name)
            .map_or(&none, |m| &m.settings);
        let p = &provider.settings;

        let max_tokens = m.max_tokens.unwrap_or_else(|| {
            let wanted = entry
                .and_then(|e| e.output_tokens)
                .map(|t| t.min(u64::from(kind.default_max_tokens())) as u32)
                .or(p.max_tokens)
                .unwrap_or_else(|| kind.default_max_tokens());
            // A small model (32k tokens for everything) with the default answer limit
            // would have almost no room for the input: every post would go to the
            // model alone. The answer gets at most half of the window.
            match entry.and_then(|e| e.input_tokens) {
                Some(window) => wanted.min(u32::try_from(window / 2).unwrap_or(u32::MAX).max(1)),
                None => wanted,
            }
        });
        let max_input_chars = m
            .max_input_chars
            .or_else(|| {
                let tokens = entry?.input_tokens?.saturating_sub(u64::from(max_tokens));
                Some((tokens * CHARS_PER_TOKEN_X10 / 10) as usize)
            })
            .or(p.max_input_chars)
            .unwrap_or_else(|| kind.default_max_input_chars());

        Ok(ModelSpec {
            key: key.to_string(),
            kind,
            api_key,
            api_url: provider
                .api_url
                .clone()
                .unwrap_or_else(|| kind.default_api_url().to_string()),
            id,
            max_tokens,
            max_input_chars,
            request_timeout_secs: m
                .request_timeout_secs
                .or(p.request_timeout_secs)
                .unwrap_or(600),
            effort: m
                .effort
                .clone()
                .or_else(|| p.effort.clone())
                .unwrap_or_else(|| "high".into()),
            effort_set: m.effort.clone().or_else(|| p.effort.clone()),
            // A model without reasoning would find no host with `require_parameters`.
            // A model that always thinks rejects "off" (400), so it is always on.
            reasoning: entry.is_some_and(|e| e.reasoning_mandatory)
                || (m.reasoning.or(p.reasoning).unwrap_or(false)
                    && entry.and_then(|e| e.reasoning).unwrap_or(true)),
            can_reason: entry.and_then(|e| e.reasoning).unwrap_or(false),
            reasoning_mandatory: entry.is_some_and(|e| e.reasoning_mandatory),
            // `sort = ""` means "not set", not a value for OpenRouter.
            sort: m
                .sort
                .clone()
                .or_else(|| p.sort.clone())
                .filter(|s| !s.trim().is_empty()),
            ignore: m
                .ignore
                .clone()
                .or_else(|| p.ignore.clone())
                .unwrap_or_default(),
            quantizations: m
                .quantizations
                .clone()
                .or_else(|| p.quantizations.clone())
                .unwrap_or_default(),
            json_schema: entry.and_then(|e| e.json_schema).unwrap_or(true),
            cli: None,
        })
    }

    /// The models the config names, as `provider/model`: `model`, `fallback`, the
    /// model tables, and for each CLI preset `cli/<preset>` plus each
    /// `allowed_models` entry.
    pub fn model_keys(&self) -> Vec<String> {
        let tables = self
            .providers
            .iter()
            .flat_map(|(provider, p)| p.models.keys().map(move |m| format!("{provider}/{m}")));
        let cli_keys = self.providers.get("cli").into_iter().flat_map(|p| {
            p.presets.iter().flat_map(|(name, preset)| {
                let base = format!("cli/{name}");
                let models = preset
                    .allowed_models
                    .iter()
                    .flatten()
                    .map(move |m| format!("cli/{name}/{m}"));
                std::iter::once(base).chain(models)
            })
        });
        let mut keys: Vec<String> = Vec::new();
        for key in std::iter::once(self.model.clone())
            .chain(self.fallback.iter().cloned())
            .chain(tables)
            .chain(cli_keys)
        {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        keys
    }

    /// Secrets from the config that must not appear in a digest. Values shorter
    /// than 16 characters are skipped (too many false matches).
    pub fn secrets(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut push = |s: &str| {
            if s.chars().count() >= 16 && !out.iter().any(|x| x == s) {
                out.push(s.to_string());
            }
        };
        for p in self.providers.values() {
            push(&p.api_key);
            for preset in p.presets.values() {
                for v in preset.env.values() {
                    push(v);
                }
            }
        }
        push(&self.telegram.bot.token);
        push(&self.telegram.app.api_hash);
        out
    }

    /// The CLI preset named by a `cli/...` model key, if any.
    pub fn cli_preset(&self, key: &str) -> Option<&CliPreset> {
        let (provider, rest) = key.split_once('/')?;
        if provider != "cli" {
            return None;
        }
        let (preset, _) = split_cli_key(rest);
        self.providers.get("cli")?.presets.get(preset)
    }

    /// Path of the agents lock file inside `data_dir`.
    pub fn agents_lock_path(&self) -> PathBuf {
        Path::new(&self.data_dir).join("agents.lock")
    }

    /// We catch empty required fields here, not on the first network call:
    /// otherwise the error shows up in the middle of a night run as a 401.
    fn validate(&self) -> Result<()> {
        let app = &self.telegram.app;
        if app.api_id == 0 || app.api_hash.is_empty() {
            bail!("telegram.app.api_id / telegram.app.api_hash are not set (get them at https://my.telegram.org)");
        }
        if app.phone.is_empty() {
            bail!("telegram.app.phone is not set");
        }
        for name in self.providers.keys() {
            if ProviderKind::from_name(name).is_none() {
                bail!("[providers.{name}]: unknown provider, it must be one of {PROVIDERS:?}");
            }
        }
        if let Some(cli) = self.providers.get("cli") {
            validate_cli_presets(cli)?;
        }
        // Only the form and the key here: whether the provider has the model is
        // checked against its list (`models.rs`). For `cli`, `model_id` checks the
        // preset and `allowed_models`.
        self.model(&self.model, None).context("model")?;
        for key in &self.fallback {
            self.model(key, None).context("fallback")?;
        }
        if self.schedule.timezone.parse::<chrono_tz::Tz>().is_err() {
            bail!(
                "schedule.timezone {:?} is unknown, an IANA name like America/New_York is needed",
                self.schedule.timezone
            );
        }
        if self.schedule.cron.is_some() {
            bail!(
                "schedule.cron is not used any more: set `cron` on each [[themes]] block \
                 (see config.example.toml)"
            );
        }
        if self.prompts.system.is_some() || self.prompts.digest_title.is_some() {
            bail!(
                "prompts.system and prompts.digest_title are not used any more: move them \
                 into a [[themes]] block as `system` and `title` (see config.example.toml)"
            );
        }
        if self.themes.is_empty() {
            bail!(
                "there is no [[themes]] block: at least one theme is needed, with `tag`, \
                 `title`, `system` and `cron` (see config.example.toml)"
            );
        }
        for (key, name) in [
            ("db_file", &self.db_file),
            ("telegram.app.session_file", &self.telegram.app.session_file),
            ("telegram.bot.session_file", &self.telegram.bot.session_file),
        ] {
            if name.is_empty() || name.contains(['/', '\\']) {
                bail!(
                    "{key} = {name:?} must be a file name, not a path: the folder is \
                     `data_dir` at the top of the config"
                );
            }
        }
        // The tag is the key of the theme in the database, so its form is strict.
        let mut tags: Vec<&str> = Vec::new();
        for theme in &self.themes {
            let tag = theme.tag.as_str();
            let word = !tag.is_empty()
                && tag
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
            if !word {
                bail!("themes: tag {tag:?} must be one word of small letters, digits, _ or -");
            }
            if tags.contains(&tag) {
                bail!("themes: tag {tag:?} is used twice");
            }
            tags.push(tag);
        }
        for theme in &self.themes {
            if theme.system.trim().is_empty() || theme.title.trim().is_empty() {
                bail!(
                    "theme {:?}: `system` and `title` must not be empty",
                    theme.tag
                );
            }
            if theme.cron.trim().is_empty() {
                bail!("theme {:?}: `cron` must not be empty", theme.tag);
            }
            // Same check as `Scheduler::new`: refuse a bad cron at load, not at midnight.
            if let Err(e) = croner::Cron::from_str(&theme.cron) {
                bail!(
                    "theme {:?}: invalid cron expression {:?}: {e}",
                    theme.tag,
                    theme.cron
                );
            }
        }
        if self.telegram.lookback_hours <= 0 {
            bail!("telegram.lookback_hours must be greater than zero");
        }
        if self.telegram.parallel_channels == 0 {
            bail!("telegram.parallel_channels must be greater than zero");
        }
        if self.telegram.max_posts_per_channel == 0 {
            bail!("telegram.max_posts_per_channel must be greater than zero");
        }
        if self.telegram.publish_retry_window_hours < 0 {
            bail!("telegram.publish_retry_window_hours cannot be negative");
        }
        Ok(())
    }
}

fn default_timezone() -> String {
    "UTC".into()
}
fn default_data_dir() -> String {
    "/data".into()
}
fn default_session_file() -> String {
    "tg.session".into()
}
fn default_db_file() -> String {
    "digest.db".into()
}
fn default_destination() -> String {
    "bot".into()
}
fn default_bot_session_file() -> String {
    "bot.session".into()
}
fn default_lookback_hours() -> i64 {
    24
}
fn default_max_posts() -> usize {
    1000
}
fn default_min_post_chars() -> usize {
    30
}
fn default_true() -> bool {
    true
}
fn default_parallel_channels() -> usize {
    5
}
fn default_pause_ms() -> u64 {
    1500
}
fn default_publish_retry_window_hours() -> i64 {
    2
}

/// The path of a state file: its name inside the data folder.
fn in_dir(dir: &str, name: &str) -> String {
    Path::new(dir).join(name).to_string_lossy().into_owned()
}

/// Telegram expects the number as digits: we remove dashes, spaces and brackets from
/// the config ourselves, or `login` fails with PHONE_NUMBER_INVALID for no reason.
/// We keep the leading `+` if it was there.
fn normalize_phone(raw: &str) -> String {
    let trimmed = raw.trim();
    let digits: String = trimmed.chars().filter(|c| c.is_ascii_digit()).collect();

    if digits.is_empty() {
        return String::new();
    }
    if trimmed.starts_with('+') {
        format!("+{digits}")
    } else {
        digits
    }
}

fn validate_cli_presets(cli: &Provider) -> Result<()> {
    for (name, preset) in &cli.presets {
        let path = format!("providers.cli.presets.{name}");
        if preset.command.is_empty() {
            bail!("{path}: command must not be empty");
        }
        if preset.settings.max_input_chars.is_none() {
            bail!("{path}: max_input_chars must be set on the preset itself");
        }
        if preset.max_prompt_bytes == Some(0) {
            bail!("{path}: max_prompt_bytes must be more than 0");
        }
        if preset.settings.request_timeout_secs.is_none() {
            bail!("{path}: request_timeout_secs must be set on the preset itself");
        }
        for (label, value) in [
            ("answer", &preset.answer),
            ("error", &preset.error),
            ("error_text", &preset.error_text),
            ("input_tokens", &preset.input_tokens),
            ("output_tokens", &preset.output_tokens),
            ("event_type", &preset.event_type),
        ] {
            if let Some(p) = value {
                if !is_json_pointer(p) {
                    bail!("{path}: {label} = {p:?} is not a JSON pointer");
                }
            }
        }
        for (label, value) in [
            ("answer_event", &preset.answer_event),
            ("usage_event", &preset.usage_event),
            ("error_event", &preset.error_event),
        ] {
            if let Some(v) = value {
                if v.is_empty() {
                    bail!("{path}: {label} must not be empty");
                }
            }
        }
        if preset.output == CliOutput::Events
            && (preset.event_type.is_none()
                || preset.answer_event.is_none()
                || preset.answer.is_none())
        {
            bail!("{path}: output = \"events\" needs event_type, answer_event and answer");
        }
        if preset.usage_event.is_some()
            && preset.input_tokens.is_none()
            && preset.output_tokens.is_none()
        {
            bail!("{path}: usage_event needs input_tokens and/or output_tokens");
        }
        if preset.error_event.is_some() && preset.error_text.is_none() {
            bail!("{path}: error_event needs error_text");
        }
        if let Some(template) = &preset.stdin_json {
            if !template.contains("{prompt}") {
                bail!("{path}: stdin_json must contain {{prompt}}");
            }
            if template.contains(['\n', '\r']) {
                bail!("{path}: stdin_json must be a single line");
            }
            let sample = template.replace("{prompt}", "\"test\"");
            if let Err(e) = serde_json::from_str::<serde_json::Value>(&sample) {
                bail!("{path}: stdin_json is not valid JSON when {{prompt}} is a string: {e}");
            }
        }
        let argv: Vec<&str> = preset
            .command
            .iter()
            .chain(preset.model_args.iter())
            .chain(preset.stdin_arg.iter())
            .map(String::as_str)
            .collect();
        for (i, arg) in argv.iter().enumerate() {
            if is_dangerous_cli_arg(arg) {
                bail!("{path}: flag {arg:?} auto-approves tools and is not allowed");
            }
            if *arg == "--permission-mode"
                && argv.get(i + 1).is_some_and(|v| *v == "bypassPermissions")
            {
                bail!(
                    "{path}: --permission-mode bypassPermissions auto-approves tools \
                     and is not allowed"
                );
            }
        }
        if preset.model_args.is_empty() {
            if preset.allowed_models.is_some() {
                bail!(
                    "{path}: empty model_args cannot be used with allowed_models \
                     (there is nowhere to put the model)"
                );
            }
        } else if !preset.model_args.iter().any(|a| a.contains("{model}")) {
            bail!("{path}: model_args must contain {{model}} when it is not empty");
        }
    }
    Ok(())
}

/// True for a denylisted auto-approve flag, including `--flag=value` forms.
fn is_dangerous_cli_arg(arg: &str) -> bool {
    let base = arg.split_once('=').map(|(f, _)| f).unwrap_or(arg);
    if DANGEROUS_CLI_FLAGS.contains(&base) {
        return true;
    }
    // `--permission-mode=bypassPermissions` as one token.
    if base == "--permission-mode" {
        if let Some((_, value)) = arg.split_once('=') {
            return value == "bypassPermissions";
        }
    }
    false
}

/// RFC 6901: empty, or starts with `/`, and `~` only as `~0` / `~1`.
fn is_json_pointer(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    if !s.starts_with('/') {
        return false;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'~' {
            if i + 1 >= bytes.len() || !matches!(bytes[i + 1], b'0' | b'1') {
                return false;
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_cli_key_preset_only() {
        assert_eq!(split_cli_key("claude"), ("claude", None));
    }

    #[test]
    fn split_cli_key_keeps_slashes_in_model() {
        assert_eq!(
            split_cli_key("opencode/anthropic/claude-sonnet-5-5"),
            ("opencode", Some("anthropic/claude-sonnet-5-5"))
        );
    }

    #[test]
    fn answer_event_value_is_not_a_pointer() {
        // Values like "text" must not be checked as JSON pointers.
        assert!(!is_json_pointer("text"));
        assert!(is_json_pointer("/part/text"));
    }

    fn parse_cli(preset_toml: &str) -> Result<Config> {
        let raw = format!(
            r#"
model = "cli/safe"
fallback = []
data_dir = "data"
[schedule]
timezone = "UTC"
[telegram.app]
api_id = 1
api_hash = "0123456789abcdef"
phone = "+10000000000"
[telegram.bot]
token = "123456:ABCDEFGHIJKLMNOPQRST"
[prompts]
user_template = "posts"
map_system = "map"
[[themes]]
tag = "dev"
title = "Dev"
system = "sys"
cron = "0 9 * * *"
[providers.cli]
{preset_toml}
"#
        );
        let mut cfg: Config = toml::from_str(&raw)?;
        cfg.telegram.app.phone = normalize_phone(&cfg.telegram.app.phone);
        cfg.validate()?;
        Ok(cfg)
    }

    fn safe_preset() -> &'static str {
        r#"
[providers.cli.presets.safe]
command = ["echo"]
model_args = ["--model", "{model}"]
allowed_models = ["opus", "sonnet"]
answer = "/result"
max_input_chars = 1000
request_timeout_secs = 60
"#
    }

    #[test]
    fn cli_preset_loads() {
        let cfg = parse_cli(safe_preset()).unwrap();
        let spec = cfg.model("cli/safe/opus", None).unwrap();
        assert_eq!(spec.kind, ProviderKind::Cli);
        assert_eq!(spec.max_input_chars, 1000);
        assert_eq!(spec.cli.as_ref().unwrap().preset, "safe");
        assert_eq!(spec.cli.as_ref().unwrap().model.as_deref(), Some("opus"));
    }

    #[test]
    fn cli_refuses_auto_flag() {
        let err = parse_cli(
            r#"
[providers.cli.presets.safe]
command = ["echo", "--auto"]
max_input_chars = 1000
request_timeout_secs = 60
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("--auto"), "{err}");
    }

    #[test]
    fn cli_refuses_dangerous_stdin_arg() {
        let err = parse_cli(
            r#"
[providers.cli.presets.safe]
command = ["echo"]
stdin_arg = "--dangerously-skip-permissions"
max_input_chars = 1000
request_timeout_secs = 60
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("--dangerously-skip-permissions"), "{err}");
    }

    #[test]
    fn cli_refuses_flag_equals_form() {
        let err = parse_cli(
            r#"
[providers.cli.presets.safe]
command = ["echo", "--yolo=true"]
max_input_chars = 1000
request_timeout_secs = 60
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("--yolo=true"), "{err}");
    }

    #[test]
    fn cli_refuses_permission_mode_bypass() {
        let err = parse_cli(
            r#"
[providers.cli.presets.safe]
command = ["echo", "--permission-mode", "bypassPermissions"]
max_input_chars = 1000
request_timeout_secs = 60
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("bypassPermissions"), "{err}");
    }

    #[test]
    fn cli_requires_max_input_chars_on_preset() {
        let err = parse_cli(
            r#"
[providers.cli.presets.safe]
command = ["echo"]
request_timeout_secs = 60
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("max_input_chars"), "{err}");
    }

    #[test]
    fn cli_events_needs_event_fields() {
        let err = parse_cli(
            r#"
[providers.cli.presets.safe]
command = ["echo"]
output = "events"
max_input_chars = 1000
request_timeout_secs = 60
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("events"), "{err}");
    }

    #[test]
    fn cli_events_accepts_answer_event_value() {
        parse_cli(
            r#"
[providers.cli.presets.safe]
command = ["echo"]
output = "events"
event_type = "/type"
answer_event = "text"
answer = "/part/text"
max_input_chars = 1000
request_timeout_secs = 60
"#,
        )
        .unwrap();
    }

    #[test]
    fn cli_empty_model_args_with_allowed_models_fails() {
        let err = parse_cli(
            r#"
[providers.cli.presets.safe]
command = ["echo"]
allowed_models = ["opus"]
max_input_chars = 1000
request_timeout_secs = 60
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("model_args"), "{err}");
    }

    #[test]
    fn cli_rejects_model_outside_allowed() {
        let cfg = parse_cli(safe_preset()).unwrap();
        let err = cfg.model_id("cli/safe/haiku").unwrap_err().to_string();
        assert!(err.contains("allowed_models"), "{err}");
    }

    #[test]
    fn cli_rejects_empty_model_after_slash() {
        let cfg = parse_cli(safe_preset()).unwrap();
        let err = cfg.model_id("cli/safe/").unwrap_err().to_string();
        assert!(err.contains("must not be empty"), "{err}");
    }

    #[test]
    fn cli_model_keys_list_presets_and_allowed() {
        let cfg = parse_cli(safe_preset()).unwrap();
        let keys = cfg.model_keys();
        assert!(keys.contains(&"cli/safe".into()), "{keys:?}");
        assert!(keys.contains(&"cli/safe/opus".into()), "{keys:?}");
        assert!(keys.contains(&"cli/safe/sonnet".into()), "{keys:?}");
    }

    #[test]
    fn cli_secrets_skip_short_values() {
        let cfg = parse_cli(
            r#"
[providers.cli.presets.safe]
command = ["echo"]
max_input_chars = 1000
request_timeout_secs = 60
env = { SHORT = "tiny", LONG = "sixteen-chars-ok" }
"#,
        )
        .unwrap();
        let secrets = cfg.secrets();
        assert!(
            secrets.iter().any(|s| s == "sixteen-chars-ok"),
            "{secrets:?}"
        );
        assert!(!secrets.iter().any(|s| s == "tiny"));
        assert!(secrets.iter().any(|s| s == "123456:ABCDEFGHIJKLMNOPQRST"));
    }

    #[test]
    fn example_config_validates_with_dummy_credentials() {
        let mut cfg: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        cfg.telegram.app.api_id = 1;
        cfg.telegram.app.api_hash = "0123456789abcdef".into();
        cfg.telegram.app.phone = normalize_phone("+10000000000");
        cfg.validate().unwrap();
        assert!(cfg.theme("world").is_some());
        assert!(cfg.theme("dev").is_some());
    }

    #[test]
    fn cli_stdin_json_validates_agy_preset() {
        let cfg = parse_cli(
            r#"
[providers.cli.presets.safe]
command = ["agy", "--input-format", "stream-json", "--output-format", "stream-json",
           "--disable-slash-commands", "--json-schema", "{schema}",
           "--print-timeout", "1800s"]
model_args = ["--model", "{model}"]
stdin_json = '{"event":"user","message":{"content":{prompt}}}'
output = "events"
event_type = "/event"
answer_event = "result"
answer = "/result/structured_output"
usage_event = "result"
input_tokens = "/result/usage/input_tokens"
output_tokens = "/result/usage/output_tokens"
error_event = "result"
error_text = "/result/error"
max_input_chars = 600000
request_timeout_secs = 1860
"#,
        )
        .unwrap();
        let spec = cfg.model("cli/safe", None).unwrap();
        assert_eq!(
            spec.cli.unwrap().config.stdin_json.as_deref(),
            Some(r#"{"event":"user","message":{"content":{prompt}}}"#)
        );
    }

    #[test]
    fn cli_stdin_json_requires_placeholder() {
        let err = parse_cli(
            r#"
[providers.cli.presets.safe]
command = ["echo"]
stdin_json = '{"event":"user"}'
max_input_chars = 1000
request_timeout_secs = 60
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("stdin_json") && err.contains("{prompt}"),
            "{err}"
        );
    }

    #[test]
    fn cli_stdin_json_rejects_multiline() {
        let err = parse_cli(
            r#"
[providers.cli.presets.safe]
command = ["echo"]
stdin_json = "{\"content\":{prompt}}\n"
max_input_chars = 1000
request_timeout_secs = 60
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("single line"), "{err}");
    }

    #[test]
    fn cli_stdin_json_rejects_invalid_json() {
        let err = parse_cli(
            r#"
[providers.cli.presets.safe]
command = ["echo"]
stdin_json = '{"event":"user","message":{"content":"{prompt}"}}'
max_input_chars = 1000
request_timeout_secs = 60
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("not valid JSON"), "{err}");
    }
}
