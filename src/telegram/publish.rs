//! Sending the digest and the delivery journal.
//!
//! Telegram itself gives idempotency: `messages.sendMessage` accepts
//! `random_id` "to prevent sending the same message twice". `random_id` is issued
//! once when a part is written to the journal and is reused in all retries,
//! including retries after a container restart. The length of the server dedup window
//! is not documented, so this lowers the risk but is not a guarantee: outside
//! `publish_retry_window_hours` only the owner retries (`/resume`).
//!
//! The high-level `Client::send_message` does not accept `random_id` — we send through
//! `invoke(messages::SendMessage { … })` and take the markup from the same HTML parser.

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use grammers_client::client::Client;
use grammers_client::parsers::parse_html_message;
use grammers_client::{tl, InvocationError};
use grammers_session::types::{PeerAuth, PeerId, PeerRef};
use std::ops::Range;
use std::path::Path;
use std::time::Duration;

use crate::cancel::Cancel;
use crate::db::{Chunk, Db, Destination, Run};
use crate::telegram::bot::Bot;
use crate::telegram::client::{flood_wait, is_auth_error};
use crate::telegram::photos;

/// Pause between parts of a long digest, so Telegram does not see it as flooding.
const PAUSE_BETWEEN_CHUNKS: Duration = Duration::from_millis(700);
/// How many times we retry a part with an unclear result before we leave the run
/// in `publishing` status and call the owner.
const MAX_ATTEMPTS: u32 = 4;

/// The result of one send attempt. The split into "unclear" and "refused" is the key:
/// an unclear result is retried with the same `random_id`, a refusal is useless to retry.
#[derive(Debug)]
pub enum SendOutcome {
    /// Telegram has the part. `sent_msg_id` can be missing — for some
    /// peers the answer has no id, and that is normal.
    Delivered { sent_msg_id: Option<i32> },
    /// Timeout, broken connection, error without a code: we save nothing, we retry.
    Unclear(String),
    /// A photo file could not be read. Nothing was sent, and a retry does not
    /// help: the part goes as text.
    PhotosLost(String),
    /// FLOOD_WAIT: how long they ask us to wait.
    Wait(Duration, String),
    /// `CHAT_WRITE_FORBIDDEN`, `PEER_ID_INVALID` and others that a retry does not fix.
    Rejected(String),
    /// The session is not valid — this is not a run error, but the end of the daemon's work.
    Auth(InvocationError),
}

/// Where the bot posts: `"bot"` is the chat with the owner (`"me"` means the same, for
/// old configs), otherwise `@channel`, where the bot must be an admin.
///
/// Resolved once, when the parts are written to the journal: changing `destination` in
/// the config and restarting does not send the rest of an undelivered digest to another chat.
pub async fn resolve_destination(bot: &Bot, destination: &str) -> Result<Destination> {
    let peer = if matches!(destination, "bot" | "me") {
        bot.owner_ref().await?
    } else {
        let username = destination.trim_start_matches('@');
        bot.client
            .resolve_username(username)
            .await
            .with_context(|| format!("could not resolve {destination}"))?
            .ok_or_else(|| anyhow!("channel {destination} not found"))?
            .to_ref()
            .await
            .map_err(|e| anyhow!("could not get a reference to {destination}: {e}"))?
            .ok_or_else(|| anyhow!("channel {destination} is not available for sending"))?
    };

    Ok(Destination {
        peer_id: peer
            .id
            .bot_api_dialog_id()
            .ok_or_else(|| anyhow!("destination {destination} has no id"))?,
        access_hash: peer.auth.hash(),
    })
}

pub fn destination_ref(dest: Destination) -> Result<PeerRef> {
    let id = PeerId::from_bot_api_dialog_id(dest.peer_id)
        .ok_or_else(|| anyhow!("{} does not look like a chat id", dest.peer_id))?;
    Ok(PeerRef {
        id,
        auth: PeerAuth::from_hash(dest.access_hash),
    })
}

/// The text and the entities of a part, as we send them.
///
/// An entity must not include spaces at its end
/// (<https://core.telegram.org/api/entities>), or Telegram can refuse the whole part
/// with `ENTITY_BOUNDS_INVALID`. The parser does not check this, and a channel title
/// or a topic title can have such spaces. We cut them here, not in the renderer:
/// the parts of an old run are already in the journal as HTML.
fn parse_part(html: &str) -> (String, Vec<tl::enums::MessageEntity>) {
    let (text, mut entities) = parse_html_message(html);
    // Offsets count UTF-16 units. Every blank character is one unit.
    let units: Vec<u16> = text.encode_utf16().collect();
    let body = trim_blank(&units, 0, units.len());

    entities.retain_mut(|entity| {
        let start = (entity.offset() as usize).max(body.start);
        let end = ((entity.offset() + entity.length()) as usize).min(body.end);
        let range = trim_blank(&units, start, end);
        if range.is_empty() {
            return false;
        }
        set_range(
            entity,
            (range.start - body.start) as i32,
            range.len() as i32,
        );
        true
    });
    (String::from_utf16_lossy(&units[body]), entities)
}

/// The range `start..end` without blank characters at both ends.
fn trim_blank(units: &[u16], mut start: usize, mut end: usize) -> Range<usize> {
    while start < end && is_blank(units[start]) {
        start += 1;
    }
    while start < end && is_blank(units[end - 1]) {
        end -= 1;
    }
    start..end.max(start)
}

/// A space, a control character, or an invisible character (zero width, text direction).
fn is_blank(unit: u16) -> bool {
    char::from_u32(unit.into()).is_some_and(|c| {
        c.is_whitespace()
            || c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{feff}')
    })
}

/// Set the range of an entity. The list has all the types that the HTML parser makes.
fn set_range(entity: &mut tl::enums::MessageEntity, offset: i32, length: i32) {
    use tl::enums::MessageEntity as E;

    macro_rules! set {
        ($($kind:ident),+) => {
            match entity {
                $(E::$kind(e) => {
                    e.offset = offset;
                    e.length = length;
                })+
                other => debug_assert!(false, "unexpected entity {other:?}"),
            }
        };
    }
    set!(
        Bold,
        Italic,
        Strike,
        Underline,
        Blockquote,
        Spoiler,
        Code,
        Pre,
        TextUrl,
        MentionName
    );
}

/// One attempt to send a part.
pub async fn send_chunk(client: &Client, peer: PeerRef, html: &str, random_id: i64) -> SendOutcome {
    let (message, entities) = parse_part(html);

    let request = tl::functions::messages::SendMessage {
        // link_preview is off: otherwise Telegram stretches the preview of the first
        // source link over the whole post and the digest layout breaks.
        no_webpage: true,
        silent: false,
        background: false,
        clear_draft: false,
        noforwards: false,
        update_stickersets_order: false,
        invert_media: false,
        allow_paid_floodskip: false,
        peer: peer.into(),
        reply_to: None,
        message,
        random_id,
        reply_markup: None,
        entities: (!entities.is_empty()).then_some(entities),
        schedule_date: None,
        schedule_repeat_period: None,
        send_as: None,
        quick_reply_shortcut: None,
        effect: None,
        allow_paid_stars: None,
        suggested_post: None,
        rich_message: None,
    };

    outcome(client.invoke(&request).await)
}

/// The Bot API limit for a photo caption, in UTF-16 units of the text without markup.
const MAX_CAPTION: usize = 1024;

/// The part text fits in a photo caption.
pub fn fits_caption(html: &str) -> bool {
    parse_part(html).0.encode_utf16().count() <= MAX_CAPTION
}

/// One attempt to send a part with photos: one photo, or an album with the caption
/// on the first photo. Album items get `random_id + position`, the same on every retry.
/// Each file is read just before upload so the whole album is not held in memory.
#[allow(clippy::too_many_arguments)]
pub async fn send_photos(
    client: &Client,
    peer: PeerRef,
    html: &str,
    photos_dir: &Path,
    run_id: i64,
    idx: usize,
    count: usize,
    random_id: i64,
) -> SendOutcome {
    let (message, entities) = parse_part(html);
    let entities = (!entities.is_empty()).then_some(entities);

    let mut uploaded = Vec::with_capacity(count);
    for pos in 0..count {
        let data = match photos::read(photos_dir, run_id, idx, pos) {
            Ok(data) => data,
            Err(e) => return SendOutcome::PhotosLost(format!("{e:#}")),
        };
        let mut stream = std::io::Cursor::new(data.as_slice());
        match client
            .upload_stream(&mut stream, data.len(), format!("{pos}.jpg"))
            .await
        {
            Ok(file) => uploaded.push(tl::enums::InputMedia::UploadedPhoto(
                tl::types::InputMediaUploadedPhoto {
                    spoiler: false,
                    live_photo: false,
                    file: file.raw,
                    stickers: None,
                    ttl_seconds: None,
                    video: None,
                },
            )),
            Err(e) => return SendOutcome::Unclear(format!("photo upload failed: {e}")),
        }
        drop(data);
    }

    if uploaded.len() == 1 {
        let request = tl::functions::messages::SendMedia {
            silent: false,
            background: false,
            clear_draft: false,
            noforwards: false,
            update_stickersets_order: false,
            invert_media: false,
            allow_paid_floodskip: false,
            peer: peer.into(),
            reply_to: None,
            media: uploaded.remove(0),
            message,
            random_id,
            reply_markup: None,
            entities,
            schedule_date: None,
            schedule_repeat_period: None,
            send_as: None,
            quick_reply_shortcut: None,
            effect: None,
            allow_paid_stars: None,
            suggested_post: None,
        };
        return photo_outcome(client.invoke(&request).await);
    }

    // An album takes only photos that are already on the server: each one goes
    // through `messages.uploadMedia` first.
    let mut items = Vec::with_capacity(uploaded.len());
    for (pos, media) in uploaded.into_iter().enumerate() {
        let request = tl::functions::messages::UploadMedia {
            business_connection_id: None,
            peer: peer.into(),
            media,
        };
        let photo = match client.invoke(&request).await {
            Ok(tl::enums::MessageMedia::Photo(tl::types::MessageMediaPhoto {
                photo: Some(tl::enums::Photo::Photo(photo)),
                ..
            })) => photo,
            Ok(other) => {
                return SendOutcome::Rejected(format!("unexpected upload answer: {other:?}"))
            }
            Err(e) => return photo_outcome(Err(e)),
        };
        let (message, entities) = if pos == 0 {
            (message.clone(), entities.clone())
        } else {
            (String::new(), None)
        };
        items.push(tl::enums::InputSingleMedia::Media(
            tl::types::InputSingleMedia {
                media: tl::enums::InputMedia::Photo(tl::types::InputMediaPhoto {
                    spoiler: false,
                    live_photo: false,
                    id: tl::enums::InputPhoto::Photo(tl::types::InputPhoto {
                        id: photo.id,
                        access_hash: photo.access_hash,
                        file_reference: photo.file_reference,
                    }),
                    ttl_seconds: None,
                    video: None,
                }),
                random_id: random_id.wrapping_add(pos as i64),
                message,
                entities,
            },
        ));
    }

    let request = tl::functions::messages::SendMultiMedia {
        silent: false,
        background: false,
        clear_draft: false,
        noforwards: false,
        update_stickersets_order: false,
        invert_media: false,
        allow_paid_floodskip: false,
        peer: peer.into(),
        reply_to: None,
        multi_media: items,
        schedule_date: None,
        send_as: None,
        quick_reply_shortcut: None,
        effect: None,
        allow_paid_stars: None,
    };
    photo_outcome(client.invoke(&request).await)
}

/// Errors that say Telegram does not accept a photo file. Telegram sent nothing
/// with this `random_id`, so the part can go as text without a duplicate.
const BAD_PHOTO_ERRORS: &[&str] = &[
    "IMAGE_PROCESS_FAILED",
    "PHOTO_INVALID_DIMENSIONS",
    "PHOTO_SAVE_FILE_INVALID",
    "PHOTO_EXT_INVALID",
    "PHOTO_CROP_SIZE_SMALL",
    "PHOTO_CROP_FILE_MISSING",
    "MEDIA_INVALID",
    "MEDIA_EMPTY",
];

/// Like `outcome`, but a bad photo is `PhotosLost`: the part goes as text.
fn photo_outcome(result: Result<tl::enums::Updates, InvocationError>) -> SendOutcome {
    if let Err(InvocationError::Rpc(rpc)) = &result {
        if BAD_PHOTO_ERRORS.iter().any(|name| rpc.is(name)) {
            return SendOutcome::PhotosLost(format!("Telegram refused the photo: {}", rpc.name));
        }
    }
    outcome(result)
}

/// What an answer of Telegram to a send means for the delivery.
fn outcome(result: Result<tl::enums::Updates, InvocationError>) -> SendOutcome {
    match result {
        Ok(updates) => SendOutcome::Delivered {
            sent_msg_id: sent_message_id(&updates),
        },
        Err(e) if is_auth_error(&e) => SendOutcome::Auth(e),
        Err(InvocationError::Rpc(rpc)) if rpc.is("RANDOM_ID_DUPLICATE") => {
            // Telegram already has a message with this random_id, it does not give the id.
            // This is a delivery, not an error.
            SendOutcome::Delivered { sent_msg_id: None }
        }
        Err(e) => match flood_wait(&e) {
            Some(wait) => SendOutcome::Wait(wait, e.to_string()),
            None => match &e {
                InvocationError::Rpc(rpc) if rpc.code == 400 || rpc.code == 403 => {
                    SendOutcome::Rejected(e.to_string())
                }
                _ => SendOutcome::Unclear(e.to_string()),
            },
        },
    }
}

/// Deliver all parts of the run that have no `delivered_at`.
///
/// Returns `Ok(None)` if everything is delivered; `Ok(Some(reason))` if the
/// run stays in `publishing` and waits for the next trigger or for the owner.
pub async fn deliver_pending(
    client: &Client,
    db: &Db,
    run: &Run,
    photos_dir: &Path,
    cancel: &Cancel,
    retry_window: Option<ChronoDuration>,
) -> Result<Option<String>> {
    let dest = run
        .destination()
        .ok_or_else(|| anyhow!("run #{} has no fixed destination", run.id))?;
    let peer = destination_ref(dest)?;

    db.mark_publishing(run.id).await?;
    let chunks = db.chunks(run.id).await?;
    let total = chunks.len();
    let mut send = Sender {
        client,
        db,
        run,
        photos_dir,
        cancel,
        retry_window,
        first_send_at: run.first_send_at,
        total,
    };

    for chunk in chunks.iter().filter(|c| c.delivered_at.is_none()) {
        // We check the shutdown token BETWEEN parts: sending itself is not cancelled,
        // or we cannot know whether the part went out or not.
        if cancel.is_cancelled() {
            return Ok(Some(format!(
                "stopped by signal: delivered {} of {total} parts",
                chunk.idx
            )));
        }
        if chunk.idx > 0 && cancel.sleep(PAUSE_BETWEEN_CHUNKS).await.is_err() {
            return Ok(Some("stopped by signal".into()));
        }

        // Photos that are lost (the folder was deleted by hand) do not hold the digest:
        // the text goes without them, and a part with only photos is skipped. Check
        // existence only — send_photos reads each file when it uploads.
        let photo_count = if chunk.photos == 0 {
            0
        } else if let Err(e) =
            photos::files_ready(photos_dir, run.id, chunk.idx as usize, chunk.photos)
        {
            tracing::warn!(run = run.id, part = chunk.idx + 1, error = %format!("{e:#}"), "photos not found, sending the text only");
            0
        } else {
            chunk.photos
        };
        if photo_count == 0 && chunk.html.is_empty() {
            db.mark_delivered(run.id, chunk.idx, None).await?;
            continue;
        }

        let sent_msg_id = match send.part(peer, chunk, photo_count, chunk.random_id).await? {
            Attempt::Delivered(id) => id,
            Attempt::Stop(reason) => return Ok(Some(reason)),
        };

        db.mark_delivered(run.id, chunk.idx, sent_msg_id).await?;
        tracing::info!(
            run = run.id,
            part = chunk.idx + 1,
            of = total,
            msg_id = ?sent_msg_id,
            "part delivered"
        );
    }

    // The completion rule is delivered_at for all parts, not sent_msg_id.
    let pending = db
        .chunks(run.id)
        .await?
        .into_iter()
        .filter(|c| c.delivered_at.is_none())
        .count();

    if pending == 0 {
        Ok(None)
    } else {
        Ok(Some(format!("parts not delivered: {pending} of {total}")))
    }
}

/// How sending one part to one recipient ended.
enum Attempt {
    Delivered(Option<i32>),
    /// Stop here: the reason goes to the owner, the run stays in `publishing`.
    Stop(String),
}

/// What all sends of one delivery share: the retry rules and the time of the
/// first attempt, from which the retry window is counted.
struct Sender<'a> {
    client: &'a Client,
    db: &'a Db,
    run: &'a Run,
    photos_dir: &'a Path,
    cancel: &'a Cancel,
    retry_window: Option<ChronoDuration>,
    first_send_at: Option<DateTime<Utc>>,
    total: usize,
}

impl Sender<'_> {
    /// Send one part to one recipient, retrying an unclear result with the same
    /// `random_id`. Only a dead session is an error: then the daemon must exit.
    async fn part(
        &mut self,
        peer: PeerRef,
        chunk: &Chunk,
        mut photo_count: usize,
        random_id: i64,
    ) -> Result<Attempt> {
        let (run, total) = (self.run, self.total);
        let mut attempt = 0;
        loop {
            if self.cancel.is_cancelled() {
                return Ok(Attempt::Stop("stopped by signal".into()));
            }
            if self
                .first_send_at
                .is_some_and(|first| retry_expired(first, self.retry_window, Utc::now()))
            {
                return Ok(Attempt::Stop(format!(
                    "auto-retry window is over: /resume {} or /abandon {}",
                    run.id, run.id
                )));
            }
            self.db.mark_first_send(run.id).await?;
            self.first_send_at.get_or_insert(Utc::now());
            attempt += 1;
            let sent = if photo_count == 0 {
                send_chunk(self.client, peer, &chunk.html, random_id).await
            } else {
                send_photos(
                    self.client,
                    peer,
                    &chunk.html,
                    self.photos_dir,
                    run.id,
                    chunk.idx as usize,
                    photo_count,
                    random_id,
                )
                .await
            };
            match sent {
                SendOutcome::Delivered { sent_msg_id } => {
                    return Ok(Attempt::Delivered(sent_msg_id))
                }
                SendOutcome::Auth(e) => {
                    return Err(anyhow::Error::new(e).context("Telegram session is not valid"))
                }
                SendOutcome::Rejected(reason) => {
                    if reason.contains("ENTITY_BOUNDS_INVALID") {
                        let (text, entities) = parse_part(&chunk.html);
                        let ranges: Vec<_> =
                            entities.iter().map(|e| (e.offset(), e.length())).collect();
                        tracing::warn!(
                            run = run.id,
                            part = chunk.idx + 1,
                            ?text,
                            ?ranges,
                            "Telegram refused the entities of this part"
                        );
                    }
                    return Ok(Attempt::Stop(format!(
                        "part {}/{total} refused: {reason}",
                        chunk.idx + 1
                    )));
                }
                SendOutcome::Wait(wait, reason) => {
                    if attempt >= MAX_ATTEMPTS {
                        return Ok(Attempt::Stop(give_up(chunk.idx, total, attempt, &reason)));
                    }
                    tracing::warn!(run = run.id, part = chunk.idx + 1, ?wait, %reason, "FLOOD_WAIT, waiting");
                    if self.cancel.sleep(wait).await.is_err() {
                        return Ok(Attempt::Stop("stopped by signal".into()));
                    }
                }
                SendOutcome::PhotosLost(reason) => {
                    tracing::warn!(run = run.id, part = chunk.idx + 1, %reason, "photos not read, sending the text only");
                    if chunk.html.is_empty() {
                        // A part with only photos: there is nothing left to send.
                        return Ok(Attempt::Delivered(None));
                    }
                    // The same `random_id`: nothing was sent with it yet.
                    photo_count = 0;
                    attempt -= 1;
                }
                SendOutcome::Unclear(reason) => {
                    if attempt >= MAX_ATTEMPTS {
                        return Ok(Attempt::Stop(give_up(chunk.idx, total, attempt, &reason)));
                    }
                    let delay = Duration::from_secs(2u64.pow(attempt));
                    tracing::warn!(run = run.id, part = chunk.idx + 1, ?delay, %reason, "unclear result, retry with the same random_id");
                    if self.cancel.sleep(delay).await.is_err() {
                        return Ok(Attempt::Stop("stopped by signal".into()));
                    }
                }
            }
        }
    }
}

fn retry_expired(
    first_send: DateTime<Utc>,
    window: Option<ChronoDuration>,
    now: DateTime<Utc>,
) -> bool {
    window.is_some_and(|window| now - first_send > window)
}

/// Send ready parts again with new `random_id`: a deliberate repeat
/// (`/last`), not a recovery.
pub async fn resend(
    client: &Client,
    peer: PeerRef,
    chunks: &[String],
    cancel: &Cancel,
) -> Result<()> {
    for (index, html) in chunks.iter().enumerate() {
        if cancel.is_cancelled() || (index > 0 && cancel.sleep(PAUSE_BETWEEN_CHUNKS).await.is_err())
        {
            anyhow::bail!("resending stopped by signal");
        }
        match send_chunk(client, peer, html, rand::random()).await {
            SendOutcome::Delivered { .. } => {}
            SendOutcome::Auth(e) => {
                return Err(anyhow::Error::new(e).context("Telegram session is not valid"))
            }
            SendOutcome::Rejected(reason)
            | SendOutcome::Unclear(reason)
            | SendOutcome::PhotosLost(reason)
            | SendOutcome::Wait(_, reason) => {
                return Err(anyhow!(
                    "could not send part {}/{}: {reason}",
                    index + 1,
                    chunks.len()
                ))
            }
        }
    }
    Ok(())
}

fn give_up(idx: i64, total: usize, attempt: u32, reason: &str) -> String {
    format!(
        "part {}/{total} not sent after {attempt} attempts: {reason}",
        idx + 1
    )
}

/// Id of the sent message, if Telegram returned it. It takes no part in the
/// logic — only in `/status` for information.
fn sent_message_id(updates: &tl::enums::Updates) -> Option<i32> {
    use tl::enums::Updates;

    match updates {
        Updates::UpdateShortSentMessage(sent) => Some(sent.id),
        Updates::UpdateShortMessage(m) => Some(m.id),
        Updates::UpdateShortChatMessage(m) => Some(m.id),
        Updates::UpdateShort(short) => new_message_id(&short.update),
        Updates::Combined(combined) => combined.updates.iter().find_map(new_message_id),
        Updates::Updates(updates) => updates.updates.iter().find_map(new_message_id),
        _ => None,
    }
}

fn new_message_id(update: &tl::enums::Update) -> Option<i32> {
    use tl::enums::Update;
    match update {
        Update::NewMessage(u) => Some(message_id(&u.message)),
        Update::NewChannelMessage(u) => Some(message_id(&u.message)),
        _ => None,
    }
}

fn message_id(message: &tl::enums::Message) -> i32 {
    use tl::enums::Message;
    match message {
        Message::Empty(m) => m.id,
        Message::Message(m) => m.id,
        Message::Service(m) => m.id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text that each entity covers. Fails when an entity is out of bounds.
    fn covered(html: &str) -> (String, Vec<String>) {
        let (text, entities) = parse_part(html);
        let units: Vec<u16> = text.encode_utf16().collect();
        let parts = entities
            .iter()
            .map(|e| {
                let start = e.offset() as usize;
                String::from_utf16(&units[start..start + e.length() as usize]).unwrap()
            })
            .collect();
        (text, parts)
    }

    #[test]
    fn an_entity_does_not_end_with_a_space() {
        let (text, parts) =
            covered("<b>Title 🦀 </b>\nText\n<a href=\"u\">🎬 Channel \u{200b}</a>");
        assert_eq!(text, "Title 🦀 \nText\n🎬 Channel");
        assert_eq!(parts, ["Title 🦀", "🎬 Channel"]);
    }

    #[test]
    fn spaces_at_the_start_move_the_entities() {
        let (text, parts) = covered("\n <b> Title</b>\n<a href=\"u\">Channel</a>\n");
        assert_eq!(text, "Title\nChannel");
        assert_eq!(parts, ["Title", "Channel"]);
    }

    #[test]
    fn an_entity_without_visible_text_is_removed() {
        let (text, parts) = covered("<b>Title</b>\nText\n<a href=\"u\"> \u{200b}</a>");
        assert_eq!(text, "Title\nText");
        assert_eq!(parts, ["Title"]);
    }

    #[test]
    fn a_clean_part_does_not_change() {
        let html = "<b>Title</b>\nText 🦀\n<a href=\"u\">A</a> · <a href=\"v\">B</a>";
        assert_eq!(parse_part(html), parse_html_message(html));
    }
}
