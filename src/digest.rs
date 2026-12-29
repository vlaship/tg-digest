//! The digest model: prompt filling, the JSON schema of the answer, link checks,
//! rendering to Telegram-HTML and splitting by the message limit.

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// The Telegram limit is 4096 characters per message, and it counts them in UTF-16
/// (emoji = 2 units). We keep a margin for service markup.
const TELEGRAM_CHUNK_LIMIT: usize = 3900;

/// Goes before the channel name in the link to a post with a video.
const VIDEO_MARK: &str = "🎬 ";

/// One channel post, already filtered and with the album merged.
#[derive(Debug, Clone)]
pub struct Post {
    /// Channel id in the database — the cursor is counted by it.
    pub channel_id: i64,
    /// How the channel is named: `@username` or `id 123`.
    pub channel: String,
    /// The display name of the channel.
    pub title: String,
    pub date: DateTime<Utc>,
    pub text: String,
    pub url: String,
    /// Where the repost is from, if it is a repost: without the label the model sees a repost
    /// and the original as two different news items and does not merge them into one item.
    pub origin: Option<String>,
    /// Ids of the messages with a photo: one for a post, several for an album.
    pub photos: Vec<i32>,
    /// The post has a video: its link in the digest gets a mark.
    pub video: bool,
}

/// A JSON answer of the model: the schema we send and the type we read must match.
pub trait Answer: DeserializeOwned {
    /// The answer as an example, for a model without a strict JSON schema: a small
    /// model copies a shape better than it reads a schema.
    const SHAPE: &'static str;

    fn schema() -> Value;

    /// How many items the answer has, for the log.
    fn items(&self) -> usize;

    /// The answer has stubs instead of real text.
    fn has_stubs(&self) -> bool {
        false
    }
}

impl Answer for Digest {
    // The values are not real, and the link check drops the address if the model
    // copies it.
    const SHAPE: &'static str = r#"{"topics":[{"title":"Headline of the event","summary":"What happened, in 1-3 sentences.","sources":[{"channel":"Channel name","url":"https://t.me/channel/123"}]}]}"#;

    fn schema() -> Value {
        response_schema()
    }

    fn items(&self) -> usize {
        self.topics.len()
    }

    fn has_stubs(&self) -> bool {
        self.defect().is_some()
    }
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct Digest {
    #[serde(default)]
    pub topics: Vec<Topic>,
}

impl Digest {
    /// Nothing to post: a title without a single topic is spam in the channel.
    pub fn is_empty(&self) -> bool {
        self.topics.is_empty()
    }

    /// Why the answer looks broken, if it does: a stub like "placeholder" instead of
    /// a topic. Such a digest must not be posted: the cursors would move, and the news
    /// would be lost.
    pub fn defect(&self) -> Option<String> {
        for topic in &self.topics {
            if let Some(defect) = topic_stub_defect(topic) {
                return Some(defect);
            }
        }
        None
    }

    /// Drop topics with an empty or placeholder title/summary. A reasoning model
    /// sometimes fills the schema with one stub item next to real ones; keeping the
    /// good topics saves the run. Returns how many topics were removed.
    pub fn strip_stubs(&mut self) -> usize {
        let before = self.topics.len();
        self.topics
            .retain(|topic| topic_stub_defect(topic).is_none());
        before - self.topics.len()
    }
}

fn topic_stub_defect(topic: &Topic) -> Option<String> {
    let title = topic.title.trim();
    let summary = topic.summary.trim();
    if title.is_empty() || summary.is_empty() || is_stub(title) || is_stub(summary) {
        let start: String = summary.chars().take(80).collect();
        return Some(format!(
            "a topic is a stub: title {title:?}, summary {start:?}"
        ));
    }
    None
}

fn is_stub(text: &str) -> bool {
    let lower = text.to_lowercase();
    // "placeholder" inside a real text is a real word too: a post about Spring
    // property placeholders is news, not a stub. So only a short text with it
    // counts, like "[placeholder]" or "Placeholder summary".
    ["placeholder", "todo", "tbd", "lorem ipsum", "..."]
        .iter()
        .any(|stub| lower == *stub)
        || (lower.contains("placeholder") && lower.chars().count() <= 40)
}

#[derive(Debug, Clone, Deserialize)]
pub struct Topic {
    pub title: String,
    pub summary: String,
    #[serde(default)]
    pub sources: Vec<Source>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Source {
    pub channel: String,
    pub url: String,
    /// The post has a video. Not from the model: `drop_foreign_sources` takes it from the post.
    #[serde(skip)]
    pub video: bool,
}

/// Strings and time zone for rendering. They live in the config: otherwise an evening run in
/// `America/New_York` would get tomorrow's date from UTC.
pub struct RenderOptions<'a> {
    pub digest_title: &'a str,
    pub timezone: Tz,
    pub now: DateTime<Utc>,
}

/// The schema of the structured answer. It lives in the code, not in the config: it is the
/// parsing contract, you cannot change it without changing `Digest`. Text instructions are
/// in `[prompts]`.
///
/// API limits: `additionalProperties: false` is required, keywords like
/// `minLength`/`maximum` are not supported.
///
/// The descriptions are part of the prompt: the model reads them next to each
/// field, and a small model follows them better than a rule far away in the text.
fn response_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["topics"],
        "properties": {
            "topics": {
                "type": "array",
                "description": "One item per event or story (or a grouped list when the system prompt asks for one), in the order from the system prompt.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["title", "summary", "sources"],
                    "properties": {
                        "title": {
                            "type": "string",
                            "description": "A short headline that names the event (or the group title from the system prompt), not a broad category. Must not be empty."
                        },
                        "summary": {
                            "type": "string",
                            "description": "1-3 sentences with the facts: who, what, where, numbers. Must not be empty."
                        },
                        "sources": {
                            "type": "array",
                            "description": "Every post about this event, at least one.",
                            "items": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["channel", "url"],
                                "properties": {
                                    "channel": {
                                        "type": "string",
                                        "description": "The channel name, as in the input."
                                    },
                                    "url": {
                                        "type": "string",
                                        "description": "The https://t.me/... link of the post, copied exactly from the input."
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    })
}

/// Schema text put into a prompt when the model has no strict JSON schema flag
/// (OpenRouter `json_object`, and every `cli` request).
pub fn schema_in_prompt<T: Answer>() -> String {
    format!(
        "Answer with JSON only, no other text. \
         The JSON must match this JSON schema:\n{}\n\n\
         The shape of the answer (the values here are not real):\n{}",
        T::schema(),
        T::SHAPE
    )
}

/// True when the digest text (titles, summaries, source fields) contains any of
/// the secrets. Returns the secret index; the secret itself is not logged.
pub fn find_secret(digest: &Digest, secrets: &[String]) -> Option<usize> {
    if secrets.is_empty() {
        return None;
    }
    for topic in &digest.topics {
        for (i, secret) in secrets.iter().enumerate() {
            if topic.title.contains(secret)
                || topic.summary.contains(secret)
                || topic
                    .sources
                    .iter()
                    .any(|s| s.channel.contains(secret) || s.url.contains(secret))
            {
                return Some(i);
            }
        }
    }
    None
}

/// We drop from the answer everything that was not in the input posts.
///
/// The prompt says "do not make up URLs", but a request is not a check. This is also
/// protection from prompt injection: a post can talk the model into adding a foreign
/// link, but only addresses of collected posts get into the digest.
///
/// Some models put the link of an article from the post text instead of the post
/// link. If such a link is in the text of a collected post, we put that post in its
/// place: the source is still a real post. A link that is in no post is dropped.
/// Returns the number of dropped links.
pub fn drop_foreign_sources(digest: &mut Digest, posts: &[Post]) -> usize {
    // A model often writes the link a bit differently: `t.me/name/1` without `https://`,
    // the username in lower case (Telegram does not care about case), `?single` at
    // the end. All of them are still the same post, so we compare a short key.
    let by_url: HashMap<String, &Post> = posts.iter().map(|p| (post_key(&p.url), p)).collect();
    let mut dropped = 0;
    let mut replaced = 0;

    for topic in &mut digest.topics {
        let mut kept: Vec<Source> = Vec::with_capacity(topic.sources.len());
        for source in topic.sources.drain(..) {
            // The label is the channel title from our list, not what the model wrote:
            // it writes `@username` in one run and the title in the next. The URL is
            // ours too, not the model's spelling of it.
            let source = if let Some(post) = by_url.get(&post_key(&source.url)) {
                Source {
                    channel: post.title.clone(),
                    url: post.url.clone(),
                    video: post.video,
                }
            } else if let Some(post) = post_with_link(posts, &source.url) {
                replaced += 1;
                Source {
                    channel: post.title.clone(),
                    url: post.url.clone(),
                    video: post.video,
                }
            } else {
                dropped += 1;
                tracing::warn!(url = %source.url, topic = %topic.title, "the link was not in the input posts, dropping it");
                continue;
            };
            // Two article links from one post give the same post twice.
            if !kept.iter().any(|k| k.url == source.url) {
                kept.push(source);
            }
        }
        topic.sources = kept;
    }
    let bare = digest
        .topics
        .iter()
        .filter(|t| t.sources.is_empty())
        .count();
    if bare > 0 {
        tracing::warn!(
            topics = bare,
            of = digest.topics.len(),
            "topics left without any source link"
        );
    }
    if replaced > 0 {
        tracing::info!(
            replaced,
            "article links replaced with the posts that have them"
        );
    }
    dropped
}

/// A post link without the scheme, `www.`, the query, the fragment and a last `/`,
/// in lower case: `https://t.me/Name/12?single` → `t.me/name/12`.
fn post_key(url: &str) -> String {
    let url = bare_link(url);
    let url = url.split(['?', '#']).next().unwrap_or(url);
    url.trim_end_matches('/').to_lowercase()
}

/// A link without the scheme, `www.` and a last `/`.
fn bare_link(url: &str) -> &str {
    let url = url.trim();
    let url = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let url = url.strip_prefix("www.").unwrap_or(url);
    url.trim_end_matches('/')
}

/// The first post whose text has this link. `https://`, `www.` and a last `/` do not count.
fn post_with_link<'a>(posts: &'a [Post], url: &str) -> Option<&'a Post> {
    let needle = bare_link(url);
    // A too short "link" would match almost any text.
    if needle.len() < 12 {
        return None;
    }
    posts.iter().find(|p| p.text.contains(needle))
}

/// Telegram puts at most 10 photos in one album.
pub const MAX_PHOTOS: usize = 10;

/// Photos for a topic: all photos of ONE source post — the one with the most photos,
/// the first source on a tie. Photos of different channels are not mixed: often it
/// is the same picture twice. Returns `(channel_id, message ids)`.
pub fn pick_photos(topic: &Topic, posts: &[Post]) -> Option<(i64, Vec<i32>)> {
    let mut best: Option<&Post> = None;
    for source in &topic.sources {
        let Some(post) = posts.iter().find(|p| p.url == source.url) else {
            continue;
        };
        if post.photos.len() > best.map_or(0, |b| b.photos.len()) {
            best = Some(post);
        }
    }
    best.map(|post| {
        let ids = post.photos.iter().take(MAX_PHOTOS).copied().collect();
        (post.channel_id, ids)
    })
}

/// The topics that get photos: at most `limit`, the ones with the most sources. On a
/// tie the first topic in the digest wins. Topics without photos do not count.
pub fn photo_topics(digest: &Digest, posts: &[Post], limit: usize) -> HashSet<usize> {
    let mut topics: Vec<usize> = (0..digest.topics.len())
        .filter(|i| pick_photos(&digest.topics[*i], posts).is_some())
        .collect();
    // The sort is stable, so the digest order stays on a tie.
    topics.sort_by_key(|i| std::cmp::Reverse(digest.topics[*i].sources.len()));
    topics.into_iter().take(limit).collect()
}

/// Input for the model: posts grouped by channel, each with a link —
/// the model must return exactly these URLs in `sources`.
pub fn format_posts(posts: &[Post]) -> String {
    let mut out = String::new();
    let mut current = i64::MIN;

    for post in posts {
        if post.channel_id != current {
            current = post.channel_id;
            out.push_str(&format!(
                "\n\n=== Channel: {} ({}) ===\n",
                post.title, post.channel
            ));
        }
        out.push_str(&format!(
            "\n--- {} | {}{}\n{}\n",
            post.date.format("%Y-%m-%d %H:%M UTC"),
            post.url,
            post.origin
                .as_ref()
                .map(|origin| format!(" | repost from: {origin}"))
                .unwrap_or_default(),
            post.text.trim()
        ));
    }
    out
}

pub fn render_user_prompt(
    template: &str,
    posts: &[Post],
    lookback_hours: i64,
    channel_count: usize,
    now: DateTime<Utc>,
    timezone: Tz,
) -> String {
    render_prompt_with(
        template,
        &format_posts(posts),
        posts.len(),
        lookback_hours,
        channel_count,
        now,
        timezone,
    )
}

/// The same, but with a ready block of material: in the reduce step summaries of
/// parts are used instead of posts.
#[allow(clippy::too_many_arguments)]
pub fn render_prompt_with(
    template: &str,
    posts_block: &str,
    post_count: usize,
    lookback_hours: i64,
    channel_count: usize,
    now: DateTime<Utc>,
    timezone: Tz,
) -> String {
    template
        .replace(
            "{{now}}",
            &now.with_timezone(&timezone)
                .format("%Y-%m-%d %H:%M %Z")
                .to_string(),
        )
        .replace("{{lookback_hours}}", &lookback_hours.to_string())
        .replace("{{post_count}}", &post_count.to_string())
        .replace("{{channel_count}}", &channel_count.to_string())
        .replace("{{posts}}", posts_block)
}

/// Overhead of one post in the prompt: date, link, separators.
const POST_OVERHEAD_CHARS: usize = 200;

/// Split posts into parts for map-reduce — by channel.
///
/// A whole channel goes into one part: condensing half of a channel feed apart
/// from the other half means losing context exactly where the model must
/// merge duplicates. A channel is split only if it alone does not fit the budget;
/// a post is never split — silently losing the tail is forbidden.
///
/// Posts come in a row by channel, so all parts stay continuous
/// slices of the original list.
pub fn split_batches(posts: &[Post], budget_chars: usize) -> Vec<&[Post]> {
    let mut batches: Vec<&[Post]> = Vec::new();
    let mut batch_start = 0;
    let mut batch_size = 0;

    for run in channel_runs(posts) {
        let posts_of_run = &posts[run.clone()];
        let run_size = batch_cost(posts_of_run);

        // The channel does not fit even into an empty part: we cut it, but first
        // we close what has been collected, so we do not mix a piece with its neighbours.
        if run_size > budget_chars {
            if batch_size > 0 {
                batches.push(&posts[batch_start..run.start]);
                batch_size = 0;
            }
            let mut start = run.start;
            let mut size = 0;
            for index in run.clone() {
                let cost = post_cost(&posts[index]);
                if size > 0 && size + cost > budget_chars {
                    batches.push(&posts[start..index]);
                    start = index;
                    size = 0;
                }
                size += cost;
            }
            batches.push(&posts[start..run.end]);
            batch_start = run.end;
            continue;
        }

        if batch_size > 0 && batch_size + run_size > budget_chars {
            batches.push(&posts[batch_start..run.start]);
            batch_start = run.start;
            batch_size = 0;
        }
        batch_size += run_size;
    }

    if batch_start < posts.len() {
        batches.push(&posts[batch_start..]);
    }
    batches
}

/// Channel borders: posts come in a row by channel, so it is enough to watch
/// for a change of `channel_id`.
fn channel_runs(posts: &[Post]) -> Vec<std::ops::Range<usize>> {
    let mut runs: Vec<std::ops::Range<usize>> = Vec::new();

    for (index, post) in posts.iter().enumerate() {
        match runs.last_mut() {
            Some(run) if posts[run.start].channel_id == post.channel_id => run.end = index + 1,
            _ => runs.push(index..index + 1),
        }
    }
    runs
}

fn post_cost(post: &Post) -> usize {
    post.text.chars().count() + POST_OVERHEAD_CHARS
}

fn batch_cost(posts: &[Post]) -> usize {
    posts.iter().map(post_cost).sum()
}

/// Split part summaries for an intermediate reduce.
///
/// Needed when there are so many summaries that together they do not fit in one request:
/// then they are reduced in several rounds. A summary that alone is bigger than
/// the budget goes into a group alone — there is nothing to cut it with.
pub fn split_partials(parts: &[Digest], budget_chars: usize) -> Vec<&[Digest]> {
    let mut groups = Vec::new();
    let mut start = 0;
    let mut size = 0;

    for (index, part) in parts.iter().enumerate() {
        let cost = partials_size(std::slice::from_ref(part));
        if size > 0 && size + cost > budget_chars {
            groups.push(&parts[start..index]);
            start = index;
            size = 0;
        }
        size += cost;
    }
    if start < parts.len() {
        groups.push(&parts[start..]);
    }
    groups
}

/// How many characters the summaries will take in the request.
pub fn partials_size(parts: &[Digest]) -> usize {
    format_partials(parts).chars().count()
}

/// Part summaries are the input for the reduce. We copy the links as they are: the final
/// digest is checked against the set of collected posts anyway, and without them
/// the model would have nothing to put in the sources.
pub fn format_partials(parts: &[Digest]) -> String {
    let mut out = String::new();

    for (index, part) in parts.iter().enumerate() {
        out.push_str(&format!("\n\n=== Summary of part {} ===\n", index + 1));
        for topic in &part.topics {
            out.push_str(&format!("\n--- {}\n{}\n", topic.title, topic.summary));
            if !topic.sources.is_empty() {
                let links: Vec<String> = topic
                    .sources
                    .iter()
                    .map(|s| format!("{} {}", s.channel, s.url))
                    .collect();
                out.push_str(&format!("Sources: {}\n", links.join(", ")));
            }
        }
    }
    out
}

/// Rendering to Telegram-HTML. We build the markup ourselves and do not ask the model: fixing
/// broken markdown from an LLM costs more than building HTML from the structure.
/// The messages for a dry run: like in a real run, but without the photos.
pub fn render_html(digest: &Digest, opts: &RenderOptions) -> Vec<String> {
    let mut messages: Vec<String> = Vec::new();
    let mut joinable = false;
    for part in render_parts(digest, opts) {
        if joinable && part.whole_topic {
            if let Some(last) = messages.last_mut() {
                if join_message(last, &part.html) {
                    continue;
                }
            }
        }
        joinable = part.whole_topic;
        messages.push(part.html);
    }
    messages
}

/// Add a topic to a message that already has topics. `false`: it does not fit,
/// and the message is not changed.
pub fn join_message(message: &mut String, html: &str) -> bool {
    if len16(message) + len16(html) + 2 > TELEGRAM_CHUNK_LIMIT {
        return false;
    }
    message.push_str("\n\n");
    message.push_str(html);
    true
}

/// A piece of the digest and the topic it belongs to (`None` for the title):
/// photos are added to the pieces of a topic.
pub struct Part {
    pub html: String,
    pub topic: Option<usize>,
    /// The piece is a complete topic, so it can share a message with other topics.
    /// `false` for the title and for a topic that is longer than one message.
    pub whole_topic: bool,
}

pub fn render_parts(digest: &Digest, opts: &RenderOptions) -> Vec<Part> {
    if digest.is_empty() {
        return Vec::new();
    }

    // The title is always its own message. Every topic is its own piece here, short
    // topics are joined later (`join_message`). `pack` cuts a topic that alone is
    // longer than the limit.
    let mut blocks: Vec<String> = Vec::new();

    let now = opts.now.with_timezone(&opts.timezone);
    let title = opts
        .digest_title
        .replace("{{date}}", &now.format("%d.%m.%Y").to_string())
        .replace("{{time}}", &now.format("%H:%M").to_string());
    blocks.push(format!("<b>{}</b>", escape(&title)));

    let mut messages: Vec<Part> = pack(blocks)
        .into_iter()
        .map(|html| Part {
            html,
            topic: None,
            whole_topic: false,
        })
        .collect();

    for (index, topic) in digest.topics.iter().enumerate() {
        let mut block = format!(
            "<b>{}</b>\n{}",
            escape(&topic.title),
            escape(&topic.summary)
        );
        if !topic.sources.is_empty() {
            let links: Vec<String> = topic
                .sources
                .iter()
                .map(|s| {
                    let mark = if s.video { VIDEO_MARK } else { "" };
                    format!(
                        "<a href=\"{}\">{mark}{}</a>",
                        escape(&s.url),
                        escape(&s.channel)
                    )
                })
                .collect();
            block.push_str(&format!("\n{}", links.join(" · ")));
        }
        let pieces = pack(vec![block]);
        let whole_topic = pieces.len() == 1;
        messages.extend(pieces.into_iter().map(|html| Part {
            html,
            topic: Some(index),
            whole_topic,
        }));
    }

    messages
}

/// We put blocks into messages by the limit, without cutting a topic in half.
/// A block that alone is longer than the limit is cut, keeping the HTML markup.
fn pack(blocks: Vec<String>) -> Vec<String> {
    let mut messages = Vec::new();
    let mut current = String::new();

    for block in blocks {
        for piece in split_oversized(block) {
            if current.is_empty() {
                current = piece;
            } else if len16(&current) + len16(&piece) + 2 <= TELEGRAM_CHUNK_LIMIT {
                current.push_str("\n\n");
                current.push_str(&piece);
            } else {
                messages.push(std::mem::take(&mut current));
                current = piece;
            }
        }
    }
    if !current.is_empty() {
        messages.push(current);
    }
    messages
}

fn split_oversized(block: String) -> Vec<String> {
    if len16(&block) <= TELEGRAM_CHUNK_LIMIT {
        return vec![block];
    }
    split_html(&block)
}

/// Split generated HTML without cutting an entity, emoji, or formatting tag.
/// Only <b> and <a> are emitted by the renderer; reopen them in each piece.
fn split_html(mut line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut tags: Vec<(&str, &str)> = Vec::new();
    let mut length = 0;
    while !line.is_empty() {
        let end = if line.starts_with('<') {
            line.find('>').unwrap() + 1
        } else if line.starts_with('&') {
            line.find(';').unwrap() + 1
        } else {
            line.chars().next().unwrap().len_utf8()
        };
        let (token, rest) = line.split_at(end);
        let closing = token.starts_with("</");
        let close_tag = if token == "<b>" {
            Some("</b>")
        } else if token.starts_with("<a ") {
            Some("</a>")
        } else {
            None
        };
        let reserve: usize = tags.iter().map(|(_, close)| len16(close)).sum();
        let extra = close_tag.map(len16).unwrap_or(0);
        if !closing && length + len16(token) + reserve + extra > TELEGRAM_CHUNK_LIMIT {
            for (_, close) in tags.iter().rev() {
                current.push_str(close);
            }
            out.push(std::mem::take(&mut current));
            for (open, _) in &tags {
                current.push_str(open);
            }
            length = len16(&current);
        }
        current.push_str(token);
        length += len16(token);
        if closing {
            tags.pop();
        } else if let Some(close) = close_tag {
            tags.push((token, close));
        }
        line = rest;
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// Splitting plain text — command replies and notifications — by the same
/// message limit.
///
/// Needed because Telegram does not cut a long message, it rejects it:
/// `/list` with fifty channels or `/status` with a long error would otherwise just
/// not arrive. We cut by lines, and a line longer than the limit — by character
/// borders; there is no markup here, nothing to break.
pub fn split_plain(text: &str) -> Vec<String> {
    if len16(text) <= TELEGRAM_CHUNK_LIMIT {
        return vec![text.to_string()];
    }

    let mut out = Vec::new();
    let mut current = String::new();

    for line in text.lines() {
        for piece in split_long_line(line) {
            if !current.is_empty() && len16(&current) + len16(&piece) + 1 > TELEGRAM_CHUNK_LIMIT {
                out.push(std::mem::take(&mut current));
            }
            if !current.is_empty() {
                current.push('\n');
            }
            current.push_str(&piece);
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn split_long_line(line: &str) -> Vec<String> {
    if len16(line) <= TELEGRAM_CHUNK_LIMIT {
        return vec![line.to_string()];
    }

    let mut out = Vec::new();
    let mut current = String::new();
    let mut length = 0;
    for symbol in line.chars() {
        let width = symbol.len_utf16();
        if length + width > TELEGRAM_CHUNK_LIMIT {
            out.push(std::mem::take(&mut current));
            length = 0;
        }
        current.push(symbol);
        length += width;
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// Telegram counts message length in UTF-16: `chars().count()` on a digest
/// with emoji gives half the real length.
fn len16(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Telegram-HTML needs `&`, `<`, `>` to be escaped; we escape the quote too,
/// or a URL with `"` would break the `href` attribute.
pub(crate) fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
