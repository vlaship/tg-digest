//! Connection, login and post selection.
//!
//! WARNING: grammers 0.10 rewrote the connection scheme compared to 0.7–0.9:
//! now a `SenderPool` (session + api_id) is created first, its `runner`
//! is spawned as a separate task, `Client::new` takes `handle`, and updates
//! come through a separate receiver of the pool. The session is a SQLite file, not the old
//! `Session::load_file_or_create`.
//! Check signatures at https://docs.rs/grammers-client/0.10.0/

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use grammers_client::client::{Client, SignInError};
use grammers_client::media::Media;
use grammers_client::{tl, InvocationError, SenderPool};
use grammers_session::storages::SqliteSession;
use grammers_session::types::{PeerAuth, PeerId, PeerRef};
use grammers_session::updates::UpdatesLike;
use grammers_session::Session as _;
use tokio::sync::mpsc::Receiver;

use crate::cancel::Cancel;
use crate::config::Config;
use crate::db::Channel;
use crate::digest::Post;

/// How many times we retry reading a channel after a temporary error.
const MAX_ATTEMPTS: u32 = 4;
/// We do not wait out a FLOOD_WAIT longer than this: the channel is excluded from the run,
/// its cursor does not move, the digest is built from the other channels.
const MAX_FLOOD_WAIT: Duration = Duration::from_secs(600);

/// A connected client together with its session and updates receiver. The pool has
/// exactly one receiver, so whoever listens for updates takes it from here.
pub struct Session {
    pub client: Client,
    pub session: Arc<SqliteSession>,
    pub updates: Receiver<UpdatesLike>,
}

/// Connect the personal account: it reads the channels.
pub async fn connect(cfg: &Config) -> Result<Session> {
    open(&cfg.telegram.app.session_file, cfg.telegram.app.api_id).await
}

/// How often `serve` rewrites the session lock while it holds `tg.session`.
const SESSION_LOCK_REFRESH: Duration = Duration::from_secs(20);
/// A lock file older than this is a process that died without deleting it.
const SESSION_LOCK_STALE: Duration = Duration::from_secs(90);
/// How long an old stamp from another machine is watched before it is taken:
/// longer than one refresh, so a live holder rewrites it in this time.
const SESSION_LOCK_WATCH: Duration = Duration::from_secs(30);

/// Held by `serve` for the whole process. Dropping it removes the lock file.
pub struct SessionHold {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    file: Arc<Mutex<Option<File>>>,
    refresh: tokio::task::JoinHandle<()>,
}

impl Drop for SessionHold {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.refresh.abort();
        if let Ok(mut guard) = self.file.lock() {
            // Close the file before deleting it. Windows cannot delete an open file.
            *guard = None;
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Marks the personal-account session as in use and keeps the stamp fresh until
/// drop. `login`, `preview` and `run --dry-run` take the same hold for the whole
/// command. A second process must refuse: Telegram allows one connection for that
/// key, and another one comes back as `AUTH_KEY_DUPLICATED`.
///
/// Across host ↔ Docker the OS file locks (LockFileEx vs flock) are not shared.
/// Only the stamp crosses the volume, so do not truncate before the lock
/// check — that would refresh a foreign stamp and hide a live holder. The two
/// clocks can also differ, so an old stamp from another machine is watched for
/// a short time: a live holder rewrites it, a dead one does not.
pub async fn hold_session(session_file: &str) -> Result<SessionHold> {
    let path = session_lock_path(session_file);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
    }
    // Read the state before the open below: creating the file would make it fresh.
    let existed = path.exists();
    let fresh = lock_is_fresh(&path);
    // truncate(false): write_stamp clears the file after we own the lock. A
    // truncate(true) here would refresh mtime before the check and hide a
    // holder on the other side of a host ↔ Docker volume.
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("could not open {}", path.display()))?;
    if try_lock_file(&file)? {
        return Err(session_busy(session_file));
    }
    // We own the OS lock, so no process on this machine holds the session.
    // Host ↔ container: flock and LockFileEx do not see each other, so a stamp
    // from another machine can still belong to a live holder.
    let machine = machine_name();
    if existed {
        let before = read_stamp(&mut file);
        if !machine.is_empty() && before.owner() == machine {
            // Its OS lock is gone, so the daemon can start again at once.
            tracing::warn!("the session lock was left by a killed process, taking it");
        } else if fresh {
            return Err(session_busy(session_file));
        } else {
            // The stamp looks old, but only by our clock. Do not trust the clock:
            // see if somebody still rewrites the stamp.
            tracing::info!(
                wait = ?SESSION_LOCK_WATCH,
                "an old session lock from another machine, checking that nobody uses it"
            );
            tokio::time::sleep(SESSION_LOCK_WATCH).await;
            if read_stamp(&mut file) != before {
                return Err(session_busy(session_file));
            }
        }
    }
    write_stamp(&mut file, &machine)?;

    let stop = Arc::new(AtomicBool::new(false));
    let shared = Arc::new(Mutex::new(Some(file)));
    let stop_task = Arc::clone(&stop);
    let file_task = Arc::clone(&shared);
    let refresh = tokio::spawn(async move {
        loop {
            tokio::time::sleep(SESSION_LOCK_REFRESH).await;
            if stop_task.load(Ordering::SeqCst) {
                break;
            }
            let mut guard = file_task.lock().unwrap_or_else(|e| e.into_inner());
            if stop_task.load(Ordering::SeqCst) {
                break;
            }
            if let Some(open) = guard.as_mut() {
                if let Err(e) = write_stamp(open, &machine) {
                    // Without a fresh stamp the other side of a host ↔ Docker
                    // volume takes the daemon for dead.
                    tracing::warn!(error = %format!("{e:#}"), "could not refresh the session lock");
                }
            }
        }
    });
    Ok(SessionHold {
        path,
        stop,
        file: shared,
        refresh,
    })
}

fn session_lock_path(session_file: &str) -> PathBuf {
    PathBuf::from(format!("{session_file}.lock"))
}

fn session_busy(session_file: &str) -> anyhow::Error {
    anyhow!(
        "the daemon is already using this Telegram session ({session_file}). \
         Stop it before login, preview or run --dry-run. A second connection gets \
         AUTH_KEY_DUPLICATED and the login is dead until you run login again. \
         If no process is using it, wait two minutes or delete {session_file}.lock"
    )
}

/// `true` when the exclusive lock is already taken.
fn try_lock_file(file: &File) -> Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(e)) => Err(e).context("could not check the session lock"),
    }
}

fn lock_is_fresh(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return true;
    };
    match modified.elapsed() {
        Ok(age) => age < SESSION_LOCK_STALE,
        // A time in the future still means someone wrote the file just now.
        Err(_) => true,
    }
}

/// The name of this machine, written into the stamp. A container has its own
/// name, so the host and the container never look like the same machine.
/// Empty when the name is not known; then a fresh stamp is never taken over.
fn machine_name() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .map(|name| name.trim().to_string())
        .unwrap_or_default()
}

/// What the lock file holds: the text and the time of the last write.
#[derive(PartialEq)]
struct Stamp {
    text: String,
    modified: Option<std::time::SystemTime>,
}

impl Stamp {
    /// The machine that wrote the stamp: the first line.
    fn owner(&self) -> &str {
        self.text.lines().next().unwrap_or("").trim()
    }
}

fn read_stamp(file: &mut File) -> Stamp {
    let mut text = String::new();
    if file.seek(SeekFrom::Start(0)).is_ok() {
        let _ = file.read_to_string(&mut text);
    }
    Stamp {
        text,
        modified: file.metadata().and_then(|meta| meta.modified()).ok(),
    }
}

/// The machine name and the writer's time. The time makes every stamp differ
/// from the one before, also where the file time is not exact.
fn write_stamp(file: &mut File, machine: &str) -> Result<()> {
    file.set_len(0)
        .context("could not update the session lock")?;
    file.seek(SeekFrom::Start(0))
        .context("could not update the session lock")?;
    file.write_all(format!("{machine}\n{}\n", Utc::now().timestamp()).as_bytes())
        .context("could not update the session lock")?;
    // No fsync: the stamp only has to be seen by a running process, and it is
    // written every few seconds for the whole life of the daemon.
    Ok(())
}

/// Open a session file, connect to Telegram and start the background task of the
/// network pool. Used for the personal account and for the bot.
pub async fn open(session_file: &str, api_id: i32) -> Result<Session> {
    let session = Arc::new(
        SqliteSession::open(session_file)
            .await
            .with_context(|| format!("could not open the session {session_file}"))?,
    );

    // Without the own user in the session cache, grammers does not ask for the update
    // state, and the command listener gets no updates.
    let self_known = session
        .peer(PeerId::self_user())
        .await
        .ok()
        .flatten()
        .is_some();
    tracing::debug!(session_file, self_known, "session opened");

    let pool = SenderPool::new(session.clone(), api_id);
    let SenderPool {
        runner,
        handle,
        updates,
    } = pool;

    // The pool does nothing by itself — it must be run.
    tokio::spawn(runner.run());

    Ok(Session {
        client: Client::new(handle),
        session,
        updates,
    })
}

/// Interactive login: the code from Telegram + the 2FA password if it is on.
pub async fn login(client: &Client, cfg: &Config) -> Result<()> {
    if client.is_authorized().await? {
        println!("Already logged in, no need to log in again.");
        return Ok(());
    }

    let phone = &cfg.telegram.app.phone;
    println!("Requesting a code for {phone}…");

    let token = client
        .request_login_code(phone, &cfg.telegram.app.api_hash)
        .await
        .context("could not request a login code")?;

    let code = prompt("Code from Telegram: ")?;

    match client.sign_in(&token, code.trim()).await {
        Ok(user) => {
            println!("Done, logged in as {}", user.id());
            Ok(())
        }
        // Without this branch accounts with two-factor authentication cannot log in.
        Err(SignInError::PasswordRequired(password_token)) => {
            let password = rpassword::prompt_password("2FA password: ")
                .context("could not read the password")?;
            let user = client
                .check_password(password_token, password.trim())
                .await
                .context("wrong 2FA password")?;
            println!("Done, logged in as {}", user.id());
            Ok(())
        }
        Err(e) => Err(anyhow!("login failed: {e}")),
    }
}

/// How often we ask Telegram if the QR code was scanned.
const QR_POLL: Duration = Duration::from_secs(3);
/// How long we wait for a scan before we give up.
const QR_TIMEOUT: Duration = Duration::from_secs(300);

/// Login with a QR code: no code is sent by SMS or to the app. Open Telegram on the
/// phone → Settings → Devices → Link Desktop Device, and scan the code in the terminal.
pub async fn login_qr(session: &Session, cfg: &Config) -> Result<()> {
    let client = &session.client;
    if client.is_authorized().await? {
        println!("Already logged in, no need to log in again.");
        return Ok(());
    }

    let export = tl::functions::auth::ExportLoginToken {
        api_id: cfg.telegram.app.api_id,
        api_hash: cfg.telegram.app.api_hash.clone(),
        except_ids: Vec::new(),
    };
    let started = std::time::Instant::now();
    let mut shown: Vec<u8> = Vec::new();

    let authorization = loop {
        if started.elapsed() > QR_TIMEOUT {
            bail!("the QR code was not scanned in time, run `login --qr` again");
        }
        let answer = match client.invoke(&export).await {
            Ok(answer) => answer,
            // The code was scanned, but the account has a 2FA password.
            Err(InvocationError::Rpc(rpc)) if rpc.is("SESSION_PASSWORD_NEEDED") => {
                return finish_with_password(client).await;
            }
            Err(e) => return Err(e).context("could not get a QR login token"),
        };
        match answer {
            tl::enums::auth::LoginToken::Token(token) => {
                // The token changes about every 30 seconds; draw the new one.
                if token.token != shown {
                    show_qr(&token.token)?;
                    shown = token.token;
                }
                tokio::time::sleep(QR_POLL).await;
            }
            // The account lives in another data center: finish the login there.
            tl::enums::auth::LoginToken::MigrateTo(migrate) => {
                session
                    .session
                    .set_home_dc_id(migrate.dc_id)
                    .await
                    .context("could not switch the data center")?;
                let import = tl::functions::auth::ImportLoginToken {
                    token: migrate.token,
                };
                match client.invoke(&import).await {
                    Ok(tl::enums::auth::LoginToken::Success(ok)) => break ok.authorization,
                    Ok(_) => bail!("Telegram did not accept the QR login, try again"),
                    Err(InvocationError::Rpc(rpc)) if rpc.is("SESSION_PASSWORD_NEEDED") => {
                        return finish_with_password(client).await;
                    }
                    Err(e) => return Err(e).context("could not finish the QR login"),
                }
            }
            tl::enums::auth::LoginToken::Success(ok) => break ok.authorization,
        }
    };

    let tl::enums::auth::Authorization::Authorization(auth) = authorization else {
        bail!("this account is not registered in Telegram");
    };
    remember_self(session, auth.user).await?;
    Ok(())
}

/// The 2FA step after a scan. `check_password` saves the own user in the session itself.
async fn finish_with_password(client: &Client) -> Result<()> {
    let password: tl::types::account::Password = client
        .invoke(&tl::functions::account::GetPassword {})
        .await
        .context("could not read the 2FA settings")?
        .into();
    let token = grammers_client::client::PasswordToken::new(password);
    let password =
        rpassword::prompt_password("2FA password: ").context("could not read the password")?;
    let user = client
        .check_password(token, password.trim())
        .await
        .context("wrong 2FA password")?;
    println!("Done, logged in as {}", user.id());
    Ok(())
}

/// Save the own user and the update state in the session, like grammers does after a
/// code login. Without the own user the command listener gets no updates.
async fn remember_self(session: &Session, user: tl::enums::User) -> Result<()> {
    let tl::enums::User::User(user) = user else {
        bail!("Telegram returned an empty user after the login");
    };
    session
        .session
        .cache_peer(grammers_session::types::PeerInfo::User {
            id: user.id,
            auth: user.access_hash.map(PeerAuth::from_hash),
            bot: Some(user.bot),
            is_self: Some(true),
        })
        .await
        .context("could not save the own user in the session")?;
    if let Ok(tl::enums::updates::State::State(state)) = session
        .client
        .invoke(&tl::functions::updates::GetState {})
        .await
    {
        session
            .session
            .set_update_state(grammers_session::types::UpdateState::All(
                grammers_session::types::UpdatesState {
                    pts: state.pts,
                    qts: state.qts,
                    date: state.date,
                    seq: state.seq,
                    channels: Vec::new(),
                },
            ))
            .await
            .context("could not save the update state")?;
    }
    println!("Done, logged in as {}", user.id);
    Ok(())
}

/// Draw the `tg://login` link as a QR code in the terminal.
fn show_qr(token: &[u8]) -> Result<()> {
    use qrcode::render::unicode::Dense1x2;
    let link = format!("tg://login?token={}", base64_url(token));
    let code = qrcode::QrCode::new(link.as_bytes()).context("could not build the QR code")?;
    // Light modules are drawn as blocks, so the code reads well on a dark terminal.
    let image = code
        .render::<Dense1x2>()
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .build();
    println!("\n{image}\n");
    println!("Telegram on the phone → Settings → Devices → Link Desktop Device, scan this code.");
    println!("Waiting for the scan…");
    Ok(())
}

/// Base64 for URLs without padding, as the `tg://login` link needs.
fn base64_url(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len() * 4 / 3 + 3);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..=chunk.len() {
            out.push(ABC[(n >> (18 - 6 * i)) as usize & 63] as char);
        }
    }
    out
}

pub async fn ensure_authorized(client: &Client) -> Result<()> {
    if !client.is_authorized().await? {
        bail!("not logged in to Telegram — run `tg-digest login`");
    }
    Ok(())
}

/// The session is revoked ("Terminate all other sessions", a deleted account).
///
/// This is not "an error of one run": there is no point in waiting it out, so the daemon
/// exits with a non-zero code on this error and asks to run `login`.
pub fn is_auth_error(error: &InvocationError) -> bool {
    const FATAL: [&str; 5] = [
        "AUTH_KEY_UNREGISTERED",
        "AUTH_KEY_DUPLICATED",
        "SESSION_REVOKED",
        "SESSION_EXPIRED",
        "USER_DEACTIVATED",
    ];
    matches!(error, InvocationError::Rpc(rpc) if FATAL.iter().any(|name| rpc.is(name)))
}

/// The same, but for an error already wrapped in `anyhow`: a run does not survive
/// such errors, the daemon must exit.
pub fn is_fatal(error: &anyhow::Error) -> bool {
    error.chain().any(|e| {
        e.downcast_ref::<InvocationError>()
            .is_some_and(is_auth_error)
    })
}

/// How long FLOOD_WAIT asks to wait, if this is FLOOD_WAIT.
pub fn flood_wait(error: &InvocationError) -> Option<Duration> {
    match error {
        InvocationError::Rpc(rpc) if rpc.is("FLOOD_WAIT") || rpc.is("FLOOD_PREMIUM_WAIT") => {
            Some(Duration::from_secs(rpc.value.unwrap_or(0) as u64))
        }
        _ => None,
    }
}

pub fn peer_ref(id: i64, access_hash: i64) -> Result<PeerRef> {
    let peer_id =
        PeerId::channel(id).ok_or_else(|| anyhow!("{id} does not look like a channel id"))?;
    Ok(PeerRef {
        id: peer_id,
        auth: PeerAuth::from_hash(access_hash),
    })
}

/// The result of collecting from all channels.
pub struct Collected {
    pub posts: Vec<Post>,
    /// Cursors of **successfully read** channels: the highest id we saw,
    /// regardless of the length filter and album merging.
    pub cursors: BTreeMap<i64, i32>,
    /// Channels excluded from the run, and the reason. Their cursor does not move.
    pub failures: Vec<(Channel, String)>,
}

/// Collect posts of the enabled channels.
///
/// The limit is the channel cursor, not a global time: a channel that failed for three
/// days gives all three days when it works again. The date matters only when
/// the cursor is 0 (a new or reset channel).
pub async fn collect_posts(
    client: &Client,
    cfg: &Config,
    channels: &[Channel],
    lookback_hours: i64,
    cancel: &Cancel,
) -> Result<Collected> {
    let since = Utc::now() - ChronoDuration::hours(lookback_hours);
    let pause = Duration::from_millis(cfg.telegram.pause_between_channels_ms);

    let mut collected = Collected {
        posts: Vec::new(),
        cursors: BTreeMap::new(),
        failures: Vec::new(),
    };

    // Up to `parallel_channels` channels are read at the same time. `buffered` gives the
    // results back in the original order: the map-reduce split needs the posts of one
    // channel to come in a row.
    let parallel = cfg.telegram.parallel_channels.max(1);
    // Boxed with an explicit `Send`: a stream of borrowing closures does not prove `Send`
    // for every lifetime, and a run is spawned from the command listener.
    let jobs: Vec<Job<'_>> = channels
        .iter()
        .enumerate()
        .map(|(index, channel)| -> Job<'_> {
            Box::pin(async move {
                // A pause between channels is the cheapest protection from FLOOD_WAIT.
                // The first `parallel` channels start at once, every next one waits.
                if index >= parallel && cancel.sleep(pause).await.is_err() {
                    return (channel, Err(ChannelError::Cancelled));
                }
                if cancel.is_cancelled() {
                    return (channel, Err(ChannelError::Cancelled));
                }
                (
                    channel,
                    fetch_channel(client, cfg, channel, since, cancel).await,
                )
            })
        })
        .collect();
    let mut results = futures_util::stream::iter(jobs).buffered(parallel);

    while let Some((channel, result)) = results.next().await {
        match result {
            Ok(batch) => {
                tracing::info!(
                    channel = %channel.label(),
                    count = batch.posts.len(),
                    cursor = batch.max_id_seen,
                    "posts collected"
                );
                if batch.max_id_seen > 0 {
                    collected.cursors.insert(channel.id, batch.max_id_seen);
                }
                collected
                    .posts
                    .extend(batch.posts.into_iter().map(|p| Post {
                        channel_id: channel.id,
                        channel: channel.label(),
                        title: channel.title.clone(),
                        date: p.date,
                        url: channel.post_url(p.msg_id),
                        origin: p.forward.as_ref().map(|f| describe_origin(f, channels)),
                        text: p.text,
                        photos: p.photos,
                        video: p.video,
                    }));
            }
            Err(ChannelError::Cancelled) => bail!("collection stopped by signal"),
            Err(ChannelError::Auth(e)) => return Err(e).context("Telegram session is not valid"),
            Err(ChannelError::Excluded(reason)) => {
                tracing::warn!(channel = %channel.label(), %reason, "channel excluded from the run");
                collected.failures.push((channel.clone(), reason));
            }
        }
    }

    Ok(collected)
}

/// Reading of one channel, ready to run next to the others.
type Job<'a> =
    Pin<Box<dyn Future<Output = (&'a Channel, Result<Batch, ChannelError>)> + Send + 'a>>;

enum ChannelError {
    /// The channel drops out of this run; we do not move the cursor, the digest is built
    /// from the other channels.
    Excluded(String),
    Auth(anyhow::Error),
    Cancelled,
}

async fn fetch_channel(
    client: &Client,
    cfg: &Config,
    channel: &Channel,
    since: DateTime<Utc>,
    cancel: &Cancel,
) -> Result<Batch, ChannelError> {
    let peer = peer_ref(channel.id, channel.access_hash)
        .map_err(|e| ChannelError::Excluded(e.to_string()))?;

    let limit = cfg.telegram.max_posts_per_channel;
    // +1: to tell "the channel ended exactly at the limit" from "we hit the limit".
    let mut iter = client.iter_messages(peer).limit(limit + 1);
    let mut raw: Vec<RawMessage> = Vec::new();
    let mut attempt = 0;

    loop {
        if cancel.is_cancelled() {
            return Err(ChannelError::Cancelled);
        }

        let result = tokio::select! {
            _ = cancel.cancelled() => return Err(ChannelError::Cancelled),
            result = iter.next() => result,
        };
        let next = match result {
            Ok(message) => {
                attempt = 0;
                message
            }
            Err(e) if is_auth_error(&e) => return Err(ChannelError::Auth(e.into())),
            Err(e) => {
                attempt += 1;
                let wait = flood_wait(&e);
                if attempt >= MAX_ATTEMPTS || wait.is_some_and(|w| w > MAX_FLOOD_WAIT) {
                    return Err(ChannelError::Excluded(format!(
                        "error reading the channel: {e}. The next run reads from the cursor"
                    )));
                }
                let delay = wait.unwrap_or_else(|| Duration::from_secs(2u64.pow(attempt)));
                tracing::warn!(channel = %channel.label(), error = %e, ?delay, "retrying the read");
                if cancel.sleep(delay).await.is_err() {
                    return Err(ChannelError::Cancelled);
                }
                continue;
            }
        };

        let Some(message) = next else { break };

        let date = message_date(&message);
        if reached_border(message.id(), date, channel.last_msg_id, since) {
            break;
        }

        // We hit the safety limit before reaching the cursor: we cannot silently cut
        // the tail, so the channel drops out of the run completely.
        if raw.len() >= limit {
            return Err(ChannelError::Excluded(format!(
                "limit of {limit} posts per run exceeded — raise telegram.max_posts_per_channel \
                 or reset the channel with /reset {}",
                channel.id
            )));
        }

        raw.push(RawMessage {
            id: message.id(),
            date,
            grouped_id: message.grouped_id(),
            text: with_hidden_links(message.text(), message.fmt_entities()),
            forward: forward_origin(message.forward_header().as_ref()),
            photo: message.photo().is_some(),
            video: has_video(&message),
        });
    }

    Ok(assemble(&raw, cfg.telegram.min_post_chars))
}

/// A video file or a round video. A GIF is a video file for Telegram too, but it is not
/// counted. A link to a video site is not counted either: it is not in the post.
fn has_video(message: &grammers_client::message::Message) -> bool {
    match message.media() {
        Some(Media::Document(file)) => {
            file.mime_type().is_some_and(|m| m.starts_with("video/")) && !file.is_animated()
        }
        _ => false,
    }
}

/// Convert a grammers message timestamp to `chrono::DateTime<Utc>`.
pub(crate) fn message_date(message: &grammers_client::message::Message) -> DateTime<Utc> {
    let ts = message.date();
    DateTime::from_timestamp(ts.as_second(), ts.subsec_nanosecond().max(0) as u32)
        .unwrap_or_default()
}

/// The collection limit. With cursor 0 (a new or reset channel) we take a window by
/// date, otherwise we read everything above the cursor, however many days that is.
fn reached_border(id: i32, date: DateTime<Utc>, cursor: i32, since: DateTime<Utc>) -> bool {
    if cursor > 0 {
        id <= cursor
    } else {
        date < since
    }
}

/// A message before album merging and the filter — in this form it is easy to use
/// in tests without Telegram.
#[derive(Debug, Clone)]
pub struct RawMessage {
    pub id: i32,
    pub date: DateTime<Utc>,
    pub grouped_id: Option<i64>,
    pub text: String,
    /// Where the repost is from, if it is a repost.
    pub forward: Option<Forward>,
    /// The message has a photo.
    pub photo: bool,
    /// The message has a video.
    pub video: bool,
}

/// The origin of a repost. It is needed so that duplicate merging does not see a repost
/// and the original as two different news items: without the label the model honestly
/// gives two items about one event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Forward {
    /// Name of the source channel, if Telegram sent it (hidden ones have none).
    pub name: Option<String>,
    /// Id of the source channel: we use it to find the title among our channels.
    pub channel_id: Option<i64>,
    /// Post number in the source channel.
    pub post_id: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct PreparedPost {
    pub msg_id: i32,
    pub date: DateTime<Utc>,
    pub text: String,
    pub forward: Option<Forward>,
    /// Ids of the messages with a photo, in album order.
    pub photos: Vec<i32>,
    /// A video in the message, or in any part of the album.
    pub video: bool,
}

pub struct Batch {
    pub posts: Vec<PreparedPost>,
    /// The highest id we saw, **before** the filter: otherwise parts of an album
    /// stay above the cursor and are read again on the next run.
    pub max_id_seen: i32,
}

/// Album merging and the short post filter.
///
/// An album = several messages with one `grouped_id`, but one publication:
/// the text is in the caption of one of the parts, we link to the earliest one.
pub fn assemble(raw: &[RawMessage], min_post_chars: usize) -> Batch {
    let mut albums: HashMap<i64, PreparedPost> = HashMap::new();
    let mut posts: Vec<PreparedPost> = Vec::new();
    let mut max_id_seen = 0;

    for message in raw {
        max_id_seen = max_id_seen.max(message.id);
        let text = message.text.trim().to_string();

        match message.grouped_id {
            Some(group) => {
                let entry = albums.entry(group).or_insert_with(|| PreparedPost {
                    msg_id: message.id,
                    date: message.date,
                    text: String::new(),
                    forward: None,
                    photos: Vec::new(),
                    video: false,
                });
                entry.video |= message.video;
                if message.photo {
                    entry.photos.push(message.id);
                }
                if entry.text.is_empty() && !text.is_empty() {
                    entry.text = text;
                }
                // The whole album is one forward, so we take the source
                // from any part that has it.
                if entry.forward.is_none() {
                    entry.forward = message.forward.clone();
                }
                // The link must lead to the first part of the album.
                if message.id < entry.msg_id {
                    entry.msg_id = message.id;
                    entry.date = message.date;
                }
            }
            None => posts.push(PreparedPost {
                msg_id: message.id,
                date: message.date,
                text,
                forward: message.forward.clone(),
                photos: if message.photo {
                    vec![message.id]
                } else {
                    Vec::new()
                },
                video: message.video,
            }),
        }
    }

    for album in albums.values_mut() {
        album.photos.sort_unstable();
    }
    posts.extend(albums.into_values());

    // Short posts are stickers, reactions and "media only": noise for the digest.
    posts.retain(|p| p.text.chars().count() >= min_post_chars);
    posts.sort_by_key(|p| p.msg_id);

    Batch { posts, max_id_seen }
}

/// A human-readable source of a repost.
///
/// If the source channel is one of ours, we take its title and a link to the
/// original post: then the model sees that the repost and the original are one
/// event, not two.
fn describe_origin(forward: &Forward, channels: &[Channel]) -> String {
    let known = forward
        .channel_id
        .and_then(|id| channels.iter().find(|c| c.id == id));

    match (known, &forward.name, forward.post_id) {
        (Some(channel), _, Some(post_id)) => {
            format!("{} ({})", channel.title, channel.post_url(post_id))
        }
        (Some(channel), _, None) => channel.title.clone(),
        (None, Some(name), _) => name.clone(),
        (None, None, _) => match forward.channel_id {
            Some(id) => format!("channel id {id}"),
            None => "hidden source".into(),
        },
    }
}

/// Where the repost is from. Hidden forwards have neither id nor name — then `None`.
fn forward_origin(header: Option<&tl::enums::MessageFwdHeader>) -> Option<Forward> {
    let tl::enums::MessageFwdHeader::Header(header) = header?;

    let channel_id = match &header.from_id {
        Some(tl::enums::Peer::Channel(peer)) => Some(peer.channel_id),
        _ => None,
    };
    let forward = Forward {
        name: header.from_name.clone(),
        channel_id,
        post_id: header.channel_post,
    };

    (forward != Forward::default()).then_some(forward)
}

/// `message.text()` gives plain text: the link from "more — [here]" is lost.
/// We add such addresses as a separate line — the model needs them for context,
/// but only links to the posts themselves go into `sources` anyway.
fn with_hidden_links(text: &str, entities: Option<&Vec<tl::enums::MessageEntity>>) -> String {
    let Some(entities) = entities else {
        return text.to_string();
    };

    // Each address once, in the order of the text. `dedup` would only drop
    // neighbours, and a post often has the same link at the start and at the end.
    let mut urls: Vec<&str> = Vec::new();
    for entity in entities {
        if let tl::enums::MessageEntity::TextUrl(e) = entity {
            let url = e.url.as_str();
            if !text.contains(url) && !urls.contains(&url) {
                urls.push(url);
            }
        }
    }

    if urls.is_empty() {
        return text.to_string();
    }
    format!("{text}\nLinks in the post: {}", urls.join(", "))
}

fn prompt(label: &str) -> Result<String> {
    use std::io::{stdin, stdout, Write};
    print!("{label}");
    stdout().flush()?;
    let mut buf = String::new();
    stdin().read_line(&mut buf)?;
    Ok(buf)
}
