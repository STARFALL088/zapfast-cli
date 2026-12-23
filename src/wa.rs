use crate::cache::{ChatRecord, CliCache, MessageRecord};
use crate::cli::{LinkArgs, ListenArgs, MediaKindArg, SendFileArgs};
use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use qrcode::QrCode;
use qrcode::render::unicode::Dense1x2;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, mpsc, watch};
use wacore::proto_helpers::{MessageBuilderExt, MessageExt};
use wacore::types::events::Event;
use whatsapp_rust::bot::{Bot, BotHandle};
use whatsapp_rust::download::{DownloadLimits, Downloadable, MediaType};
use whatsapp_rust::media::{
    AudioOptions, DocumentOptions, ImageOptions, VideoOptions, audio_message, document_message,
    image_message, video_message,
};
use whatsapp_rust::pair_code::PairCodeOptions;
use whatsapp_rust::store::SqliteStore;
use whatsapp_rust::upload::UploadOptions;
use whatsapp_rust::waproto::whatsapp as wa;
use whatsapp_rust::{Client, Jid};

#[derive(Debug, Clone, Serialize)]
pub struct IncomingNotice {
    pub chat_jid: String,
    pub sender_jid: String,
    pub sender_name: String,
    pub from_me: bool,
    pub ts: i64,
    pub message_id: String,
    pub body: String,
    pub downloaded_file: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SendOutput {
    pub to: String,
    pub message_id: String,
    pub kind: String,
    pub file: Option<String>,
}

struct SessionSignals {
    connected_tx: watch::Sender<bool>,
    connected_rx: watch::Receiver<bool>,
    logged_out_tx: watch::Sender<Option<String>>,
    logged_out_rx: watch::Receiver<Option<String>>,
    offline_sync_done: Notify,
    history_sync_batches: AtomicUsize,
}

impl SessionSignals {
    fn new() -> Arc<Self> {
        let (connected_tx, connected_rx) = watch::channel(false);
        let (logged_out_tx, logged_out_rx) = watch::channel(None);
        Arc::new(Self {
            connected_tx,
            connected_rx,
            logged_out_tx,
            logged_out_rx,
            offline_sync_done: Notify::new(),
            history_sync_batches: AtomicUsize::new(0),
        })
    }
}

struct SessionRunner {
    client: Arc<Client>,
    handle: BotHandle,
    signals: Arc<SessionSignals>,
}

impl SessionRunner {
    async fn wait_connected(&self, timeout: Duration) -> Result<()> {
        let mut conn_rx = self.signals.connected_rx.clone();
        let mut out_rx = self.signals.logged_out_rx.clone();
        if *conn_rx.borrow() {
            return Ok(());
        }
        if let Some(reason) = out_rx.borrow().clone() {
            bail!("device logged out: {reason}");
        }

        tokio::select! {
            _ = tokio::time::sleep(timeout) => {
                bail!("timed out after {}s waiting for WhatsApp connection", timeout.as_secs());
            }
            res = async {
                loop {
                    tokio::select! {
                        changed = conn_rx.changed() => {
                            if changed.is_err() {
                                bail!("connection watch closed");
                            }
                            if *conn_rx.borrow() {
                                return Ok(());
                            }
                        }
                        changed = out_rx.changed() => {
                            if changed.is_err() {
                                bail!("logout watch closed");
                            }
                            if let Some(reason) = out_rx.borrow().clone() {
                                bail!("device logged out: {reason}");
                            }
                        }
                    }
                }
            } => res,
        }
    }

    async fn shutdown(self) {
        let _ = self.handle.shutdown().await;
    }
}

/// Render a WhatsApp QR payload using dense half-block Unicode characters.
pub fn render_qr_terminal(code: &str) -> Result<String> {
    let qr = QrCode::new(code.as_bytes()).context("failed to encode QR payload")?;
    Ok(qr
        .render::<Dense1x2>()
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .quiet_zone(true)
        .build())
}

async fn start_session(
    session_db: &Path,
    cache: Arc<Mutex<CliCache>>,
    pair_opts: Option<PairCodeOptions>,
    show_pairing_prompts: bool,
    live_tx: Option<mpsc::UnboundedSender<IncomingNotice>>,
    download_dir: Option<PathBuf>,
) -> Result<SessionRunner> {
    if let Some(parent) = session_db.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create session dir {}", parent.display()))?;
    }

    let db_str = session_db
        .to_str()
        .context("session DB path is not valid UTF-8")?;
    let store = SqliteStore::open(db_str)
        .await
        .with_context(|| format!("failed to open whatsapp-rust SqliteStore at {db_str}"))?;

    let signals = SessionSignals::new();
    let signals_cb = Arc::clone(&signals);

    let mut builder = Bot::builder().with_backend(store);
    if let Some(opts) = pair_opts {
        builder = builder.with_pair_code(opts);
    }

    let bot = builder
        .on_event(move |event, client| {
            let signals = Arc::clone(&signals_cb);
            let cache = Arc::clone(&cache);
            let live_tx = live_tx.clone();
            let download_dir = download_dir.clone();
            async move {
                handle_event(
                    &event,
                    &client,
                    &signals,
                    &cache,
                    show_pairing_prompts,
                    live_tx.as_ref(),
                    download_dir.as_deref(),
                )
                .await;
            }
        })
        .build()
        .await
        .map_err(|e| anyhow!("failed to initialize whatsapp-rust Bot: {e}"))?;

    let client = bot.client();
    let handle = bot.spawn();
    Ok(SessionRunner {
        client,
        handle,
        signals,
    })
}

async fn handle_event(
    event: &Event,
    client: &Arc<Client>,
    signals: &SessionSignals,
    cache: &Arc<Mutex<CliCache>>,
    show_pairing_prompts: bool,
    live_tx: Option<&mpsc::UnboundedSender<IncomingNotice>>,
    download_dir: Option<&Path>,
) {
    match event {
        Event::PairingQrCode(qr) if show_pairing_prompts => {
            println!("\nScan this QR code in WhatsApp -> Linked Devices:");
            match render_qr_terminal(&qr.code) {
                Ok(rendered) => println!("{rendered}"),
                Err(err) => eprintln!("QR render error ({err}); raw payload: {}", qr.code),
            }
            println!("(QR valid for ~{}s)\n", qr.timeout.as_secs());
        }
        Event::PairingCode(pc) if show_pairing_prompts => {
            println!(
                "\nEnter pairing code on your phone (WhatsApp -> Linked Devices -> Link with phone number):\n  {}\n(valid for ~{}s)\n",
                pc.code,
                pc.timeout.as_secs()
            );
        }
        Event::PairingCodeError(err) => {
            eprintln!("Pairing code error: {}", err.error);
        }
        Event::PairSuccess(_) => {
            println!("Device paired cleanly; finishing Noise/Signal handshake...");
        }
        Event::Connected(_) => {
            let _ = signals.connected_tx.send(true);
        }
        Event::LoggedOut(lo) => {
            let _ = signals.logged_out_tx.send(Some(format!("{lo:?}")));
        }
        Event::OfflineSyncCompleted(_) => {
            signals.offline_sync_done.notify_waiters();
        }
        Event::HistorySync(hs) => {
            if let Some(decoded) = hs.get() {
                if let Ok(guard) = cache.lock() {
                    ingest_history_sync(&guard, decoded);
                }
                signals.history_sync_batches.fetch_add(1, Ordering::Relaxed);
            }
        }
        Event::ContactUpdate(cu) => {
            if let Ok(guard) = cache.lock() {
                let name = cu
                    .action
                    .full_name
                    .as_deref()
                    .or(cu.action.first_name.as_deref())
                    .unwrap_or("");
                let pn = cu.action.pn_jid.as_deref().unwrap_or("");
                let lid = cu.action.lid_jid.as_deref().unwrap_or("");
                let phone = extract_phone(pn).unwrap_or_else(|| extract_phone(&cu.jid.to_string()).unwrap_or_default());
                let ts = cu.action_timestamp.unwrap_or(cu.timestamp).timestamp();
                let _ = guard.upsert_contact(&cu.jid.to_string(), name, &phone, lid, ts);
            }
        }
        Event::Messages(batch) => {
            for inbound in batch.messages.iter() {
                let downloaded_file = if let Some(dir) = download_dir {
                    try_download_attachment(client, &inbound.message, &inbound.info.id, dir)
                        .await
                        .map(|p| p.display().to_string())
                } else {
                    None
                };

                let chat_jid = inbound.info.source.chat.to_string();
                let sender_jid = inbound.info.source.sender.to_string();
                let sender_name = inbound.info.push_name.to_string();
                let body = summarize_wa_message(&inbound.message);
                let ts = inbound.info.timestamp.timestamp();
                let message_id = inbound.info.id.to_string();
                let kind = if inbound.info.source.is_group {
                    "group"
                } else {
                    "dm"
                };

                if let Ok(guard) = cache.lock() {
                    if !sender_name.is_empty() && !inbound.info.source.is_from_me {
                        let phone = extract_phone(&sender_jid).unwrap_or_default();
                        let _ = guard.upsert_contact(&sender_jid, &sender_name, &phone, "", ts);
                    }
                    let chat_title = if inbound.info.source.is_group {
                        ""
                    } else {
                        &sender_name
                    };
                    let _ = guard.upsert_chat(&chat_jid, chat_title, kind, &body, ts, None);
                    let _ = guard.insert_message(&MessageRecord {
                        chat_jid: chat_jid.clone(),
                        message_id: message_id.clone(),
                        sender_jid: sender_jid.clone(),
                        sender_name: sender_name.clone(),
                        from_me: inbound.info.source.is_from_me,
                        ts,
                        body: body.clone(),
                    });
                }

                if let Some(tx) = live_tx {
                    let _ = tx.send(IncomingNotice {
                        chat_jid,
                        sender_jid,
                        sender_name,
                        from_me: inbound.info.source.is_from_me,
                        ts,
                        message_id,
                        body,
                        downloaded_file,
                    });
                }
            }
        }
        _ => {}
    }
}

fn ingest_history_sync(cache: &CliCache, hs: &wa::HistorySync) {
    let now = Utc::now().timestamp();

    for p in &hs.pushnames {
        let Some(id) = p.id.as_deref() else { continue };
        let name = p.pushname.as_deref().unwrap_or("");
        if !name.is_empty() {
            let phone = extract_phone(id).unwrap_or_default();
            let _ = cache.upsert_contact(id, name, &phone, "", now);
        }
    }

    for ic in &hs.inline_contacts {
        let name = ic
            .full_name
            .as_deref()
            .or(ic.first_name.as_deref())
            .unwrap_or("");
        let pn = ic.pn_jid.as_deref().unwrap_or("");
        let lid = ic.lid_jid.as_deref().unwrap_or("");
        let jid = if !pn.is_empty() { pn } else { lid };
        if !jid.is_empty() {
            let phone = extract_phone(pn).unwrap_or_default();
            let _ = cache.upsert_contact(jid, name, &phone, lid, now);
        }
    }

    for map in &hs.phone_number_to_lid_mappings {
        let Some(pn) = map.pn_jid.as_deref() else { continue };
        let Some(lid) = map.lid_jid.as_deref() else { continue };
        let phone = extract_phone(pn).unwrap_or_default();
        let _ = cache.upsert_contact(pn, "", &phone, lid, now);
    }

    for conv in &hs.conversations {
        let jid = conv.id.as_str();
        if jid.is_empty() {
            continue;
        }
        let kind = if jid.ends_with("@g.us") { "group" } else { "dm" };
        let title = conv
            .name
            .as_deref()
            .or(conv.display_name.as_deref())
            .unwrap_or("");
        let mut last_ts = conv
            .last_msg_timestamp
            .or(conv.conversation_timestamp)
            .unwrap_or(0) as i64;
        let mut last_body = String::new();

        for item in &conv.messages {
            let Some(web) = item.message.as_option() else {
                continue;
            };
            let Some(key) = web.key.as_option() else {
                continue;
            };
            let Some(msg_id) = key.id.as_deref() else {
                continue;
            };
            let ts = web.message_timestamp.unwrap_or(0) as i64;
            let from_me = key.from_me.unwrap_or(false);
            let sender_jid = key
                .participant
                .as_deref()
                .or(web.participant.as_deref())
                .unwrap_or(jid);
            let sender_name = web.push_name.as_deref().unwrap_or("");
            let body = web
                .message
                .as_option()
                .map(summarize_wa_message)
                .unwrap_or_else(|| "[message]".to_string());

            if ts >= last_ts {
                last_ts = ts;
                last_body = body.clone();
            }

            let _ = cache.insert_message(&MessageRecord {
                chat_jid: jid.to_string(),
                message_id: msg_id.to_string(),
                sender_jid: sender_jid.to_string(),
                sender_name: sender_name.to_string(),
                from_me,
                ts,
                body,
            });
        }

        let count = if conv.participant.is_empty() {
            None
        } else {
            Some(conv.participant.len() as u32)
        };
        let _ = cache.upsert_chat(jid, title, kind, &last_body, last_ts, count);
    }
}

fn extract_phone(jid: &str) -> Option<String> {
    if !jid.ends_with("@s.whatsapp.net") && !jid.ends_with("@hosted") {
        return None;
    }
    let user = jid.split('@').next()?;
    let phone = user.split(':').next()?;
    if phone.chars().all(|c| c.is_ascii_digit()) && !phone.is_empty() {
        Some(phone.to_string())
    } else {
        None
    }
}

/// Extract human-readable text or attachment tag from a WhatsApp protobuf [`wa::Message`].
pub fn summarize_wa_message(msg: &wa::Message) -> String {
    if let Some(txt) = msg.text_content() {
        let trimmed = txt.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }

    let base = msg.get_base_message();
    let caption = msg
        .get_caption()
        .map(str::trim)
        .filter(|c| !c.is_empty());

    let tag = if base.image_message.as_option().is_some() {
        "[image]".to_string()
    } else if base.video_message.as_option().is_some() {
        "[video]".to_string()
    } else if let Some(doc) = base.document_message.as_option() {
        match doc.file_name.as_deref() {
            Some(name) if !name.is_empty() => format!("[doc: {name}]"),
            _ => "[doc]".to_string(),
        }
    } else if base.audio_message.as_option().is_some() {
        "[audio]".to_string()
    } else if base.sticker_message.as_option().is_some() {
        "[sticker]".to_string()
    } else if base.location_message.as_option().is_some()
        || base.live_location_message.as_option().is_some()
    {
        "[location]".to_string()
    } else if base.contact_message.as_option().is_some()
        || base.contacts_array_message.as_option().is_some()
    {
        "[contact]".to_string()
    } else if base.poll_creation_message.as_option().is_some()
        || base.poll_creation_message_v2.as_option().is_some()
        || base.poll_creation_message_v3.as_option().is_some()
    {
        "[poll]".to_string()
    } else if base.reaction_message.as_option().is_some() {
        "[reaction]".to_string()
    } else {
        "[message]".to_string()
    };

    match caption {
        Some(c) => format!("{tag} {c}"),
        None => tag,
    }
}

async fn try_download_attachment(
    client: &Arc<Client>,
    msg: &wa::Message,
    message_id: &str,
    dir: &Path,
) -> Option<PathBuf> {
    let base = msg.get_base_message();
    if let Some(doc) = base.document_message.as_option() {
        let fallback = format!(
            "{message_id}.{}",
            ext_from_mime(doc.mimetype.as_deref(), "bin")
        );
        let name = sanitize_filename(doc.file_name.as_deref().unwrap_or(&fallback));
        return download_to_dir(client, doc, &name, dir).await;
    }
    if let Some(img) = base.image_message.as_option() {
        let name = format!(
            "{message_id}.{}",
            ext_from_mime(img.mimetype.as_deref(), "jpg")
        );
        return download_to_dir(client, img, &name, dir).await;
    }
    if let Some(vid) = base.video_message.as_option() {
        let name = format!(
            "{message_id}.{}",
            ext_from_mime(vid.mimetype.as_deref(), "mp4")
        );
        return download_to_dir(client, vid, &name, dir).await;
    }
    if let Some(aud) = base.audio_message.as_option() {
        let name = format!(
            "{message_id}.{}",
            ext_from_mime(aud.mimetype.as_deref(), "ogg")
        );
        return download_to_dir(client, aud, &name, dir).await;
    }
    if let Some(stk) = base.sticker_message.as_option() {
        let name = format!(
            "{message_id}.{}",
            ext_from_mime(stk.mimetype.as_deref(), "webp")
        );
        return download_to_dir(client, stk, &name, dir).await;
    }
    None
}

async fn download_to_dir(
    client: &Arc<Client>,
    downloadable: &dyn Downloadable,
    filename: &str,
    dir: &Path,
) -> Option<PathBuf> {
    if std::fs::create_dir_all(dir).is_err() {
        return None;
    }
    let limits = DownloadLimits::new(104_857_600, 104_857_600);
    let data = match client.download(downloadable, limits).await {
        Ok(bytes) => bytes,
        Err(err) => {
            eprintln!("Media download error ({filename}): {err}");
            return None;
        }
    };
    let dest = dir.join(sanitize_filename(filename));
    match std::fs::write(&dest, data) {
        Ok(_) => Some(dest),
        Err(err) => {
            eprintln!("Failed writing {}: {err}", dest.display());
            None
        }
    }
}

fn sanitize_filename(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment.bin");
    let clean: String = base
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == '\0' {
                '_'
            } else {
                c
            }
        })
        .collect();
    if clean.is_empty() || clean == "." || clean == ".." {
        "attachment.bin".to_string()
    } else {
        clean
    }
}

fn ext_from_mime(mime: Option<&str>, fallback: &str) -> String {
    let Some(m) = mime else {
        return fallback.to_string();
    };
    let bare = m.split(';').next().unwrap_or(m).trim();
    mime_guess2::get_mime_extensions_str(bare)
        .and_then(|exts| exts.first().copied())
        .unwrap_or(fallback)
        .to_string()
}

/// Pair this CLI session via terminal QR code or 8-char phone pairing code.
pub async fn cmd_link(
    session_db: &Path,
    cache: Arc<Mutex<CliCache>>,
    args: &LinkArgs,
) -> Result<()> {
    let pair_opts = args.phone.as_ref().map(|phone| {
        let digits: String = phone.chars().filter(|c| c.is_ascii_digit()).collect();
        PairCodeOptions {
            phone_number: digits,
            custom_code: args.code.clone(),
            ..Default::default()
        }
    });
    if args.code.is_some() && args.phone.is_none() {
        bail!("--code requires --phone <number>");
    }

    let runner = start_session(session_db, Arc::clone(&cache), pair_opts, true, None, None).await?;
    println!("Waiting for pairing / connection (session: {})...", session_db.display());
    runner.wait_connected(Duration::from_secs(180)).await?;
    println!("Connected to WhatsApp!");

    if args.wait_sync > 0 {
        println!("Refreshing groups and awaiting initial HistorySync ({}s max)...", args.wait_sync);
        refresh_groups_into_cache(&runner.client, &cache).await;
        wait_for_sync_window(&runner.signals, Duration::from_secs(args.wait_sync)).await;
    }

    runner.shutdown().await;
    println!("Session saved at {}", session_db.display());
    Ok(())
}

/// Sync participating groups and drain offline/history events for `seconds`.
pub async fn cmd_sync(
    session_db: &Path,
    cache: Arc<Mutex<CliCache>>,
    seconds: u64,
    quiet: bool,
) -> Result<usize> {
    let runner = start_session(session_db, Arc::clone(&cache), None, false, None, None).await?;
    runner.wait_connected(Duration::from_secs(30)).await?;

    let groups_count = refresh_groups_into_cache(&runner.client, &cache).await;
    if !quiet {
        eprintln!("Connected; synced {groups_count} participating group(s), draining events ({seconds}s)...");
    }
    wait_for_sync_window(&runner.signals, Duration::from_secs(seconds)).await;

    let batches = runner.signals.history_sync_batches.load(Ordering::Relaxed);
    runner.shutdown().await;
    Ok(batches)
}

/// Connect, fetch live participating groups from WhatsApp, update local cache, and return them.
pub async fn cmd_refresh_groups(
    session_db: &Path,
    cache: Arc<Mutex<CliCache>>,
) -> Result<Vec<ChatRecord>> {
    let runner = start_session(session_db, Arc::clone(&cache), None, false, None, None).await?;
    runner.wait_connected(Duration::from_secs(30)).await?;
    let groups = runner
        .client
        .groups()
        .list_participating()
        .await
        .map_err(|e| anyhow!("failed to list participating groups: {e}"))?;

    let now = Utc::now().timestamp();
    if let Ok(guard) = cache.lock() {
        for g in &groups {
            let _ = guard.upsert_chat(
                &g.id.to_string(),
                g.subject.as_deref().unwrap_or(""),
                "group",
                "",
                now,
                g.participant_count,
            );
        }
    }
    runner.shutdown().await;

    let guard = cache
        .lock()
        .map_err(|_| anyhow!("cache mutex poisoned"))?;
    guard.list_groups(None)
}

async fn refresh_groups_into_cache(client: &Client, cache: &Arc<Mutex<CliCache>>) -> usize {
    let Ok(groups) = client.groups().list_participating().await else {
        return 0;
    };
    let now = Utc::now().timestamp();
    if let Ok(guard) = cache.lock() {
        for g in &groups {
            let _ = guard.upsert_chat(
                &g.id.to_string(),
                g.subject.as_deref().unwrap_or(""),
                "group",
                "",
                now,
                g.participant_count,
            );
        }
    }
    groups.len()
}

async fn wait_for_sync_window(signals: &SessionSignals, max_wait: Duration) {
    if max_wait.is_zero() {
        return;
    }
    tokio::select! {
        _ = tokio::time::sleep(max_wait) => {}
        _ = signals.offline_sync_done.notified() => {
            // Allow compressed HistorySync chunks queued right around offline-complete to settle.
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
}

/// Connect, encrypt, and send a plain text WhatsApp message.
pub async fn cmd_send(
    session_db: &Path,
    cache: Arc<Mutex<CliCache>>,
    jid: Jid,
    text: &str,
) -> Result<SendOutput> {
    let runner = start_session(session_db, Arc::clone(&cache), None, false, None, None).await?;
    runner.wait_connected(Duration::from_secs(30)).await?;

    let res = runner
        .client
        .send_message(jid.clone(), wa::Message::text(text))
        .await
        .map_err(|e| anyhow!("send_message failed: {e}"))?;

    let now = Utc::now().timestamp();
    let msg_id = res.message_id.to_string();
    let chat_jid = res.to.to_string();
    let kind = if chat_jid.ends_with("@g.us") { "group" } else { "dm" };
    if let Ok(guard) = cache.lock() {
        let _ = guard.upsert_chat(&chat_jid, "", kind, text, now, None);
        let _ = guard.insert_message(&MessageRecord {
            chat_jid: chat_jid.clone(),
            message_id: msg_id.clone(),
            sender_jid: "me".to_string(),
            sender_name: "me".to_string(),
            from_me: true,
            ts: now,
            body: text.to_string(),
        });
    }

    tokio::time::sleep(Duration::from_millis(400)).await;
    runner.shutdown().await;
    Ok(SendOutput {
        to: chat_jid,
        message_id: msg_id,
        kind: "text".to_string(),
        file: None,
    })
}

/// Encrypt, upload, and send a file attachment (document, image, video, or audio).
pub async fn cmd_send_file(
    session_db: &Path,
    cache: Arc<Mutex<CliCache>>,
    jid: Jid,
    args: &SendFileArgs,
) -> Result<SendOutput> {
    if !args.file.is_file() {
        bail!("file does not exist: {}", args.file.display());
    }
    let data = tokio::fs::read(&args.file)
        .await
        .with_context(|| format!("failed reading {}", args.file.display()))?;
    let mime = mime_guess2::from_path(&args.file)
        .first_or_octet_stream()
        .to_string();
    let display_name = args
        .name
        .clone()
        .or_else(|| {
            args.file
                .file_name()
                .and_then(|s| s.to_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "attachment.bin".to_string());

    let effective_kind = resolve_media_kind(args.kind, &mime);
    let media_type = match effective_kind {
        MediaKindArg::Image => MediaType::Image,
        MediaKindArg::Video => MediaType::Video,
        MediaKindArg::Audio => MediaType::Audio,
        MediaKindArg::Doc | MediaKindArg::Auto => MediaType::Document,
    };

    let runner = start_session(session_db, Arc::clone(&cache), None, false, None, None).await?;
    runner.wait_connected(Duration::from_secs(30)).await?;

    let upload = runner
        .client
        .upload(data, media_type, UploadOptions::default())
        .await
        .map_err(|e| anyhow!("media upload failed: {e}"))?;

    let caption = args.caption.clone();
    let (msg, kind_label) = match effective_kind {
        MediaKindArg::Image => {
            let mut opts = ImageOptions::default();
            opts.caption = caption.clone();
            opts.mimetype = Some(mime);
            (image_message(upload, opts), "image")
        }
        MediaKindArg::Video => {
            let mut opts = VideoOptions::default();
            opts.caption = caption.clone();
            opts.mimetype = Some(mime);
            (video_message(upload, opts), "video")
        }
        MediaKindArg::Audio => {
            let mut opts = AudioOptions::default();
            opts.mimetype = Some(mime);
            opts.ptt = Some(args.ptt);
            (audio_message(upload, opts), "audio")
        }
        MediaKindArg::Doc | MediaKindArg::Auto => {
            let mut opts = DocumentOptions::default();
            opts.mimetype = Some(mime);
            opts.file_name = Some(display_name.clone());
            opts.caption = caption.clone();
            (document_message(upload, opts), "document")
        }
    };

    let res = runner
        .client
        .send_message(jid.clone(), msg)
        .await
        .map_err(|e| anyhow!("send_message failed: {e}"))?;

    let now = Utc::now().timestamp();
    let msg_id = res.message_id.to_string();
    let chat_jid = res.to.to_string();
    let chat_kind = if chat_jid.ends_with("@g.us") { "group" } else { "dm" };
    let summary = match caption {
        Some(c) if !c.is_empty() => format!("[{kind_label}: {display_name}] {c}"),
        _ => format!("[{kind_label}: {display_name}]"),
    };
    if let Ok(guard) = cache.lock() {
        let _ = guard.upsert_chat(&chat_jid, "", chat_kind, &summary, now, None);
        let _ = guard.insert_message(&MessageRecord {
            chat_jid: chat_jid.clone(),
            message_id: msg_id.clone(),
            sender_jid: "me".to_string(),
            sender_name: "me".to_string(),
            from_me: true,
            ts: now,
            body: summary,
        });
    }

    tokio::time::sleep(Duration::from_millis(500)).await;
    runner.shutdown().await;
    Ok(SendOutput {
        to: chat_jid,
        message_id: msg_id,
        kind: kind_label.to_string(),
        file: Some(display_name),
    })
}

fn resolve_media_kind(arg: MediaKindArg, mime: &str) -> MediaKindArg {
    if !matches!(arg, MediaKindArg::Auto) {
        return arg;
    }
    if matches!(
        mime,
        "image/jpeg" | "image/png" | "image/webp" | "image/gif"
    ) {
        MediaKindArg::Image
    } else if mime.starts_with("video/") {
        MediaKindArg::Video
    } else if mime.starts_with("audio/") {
        MediaKindArg::Audio
    } else {
        MediaKindArg::Doc
    }
}

/// Stay connected, stream incoming messages (text or JSONL), and optionally save media attachments.
pub async fn cmd_listen(
    session_db: &Path,
    cache: Arc<Mutex<CliCache>>,
    args: &ListenArgs,
) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel::<IncomingNotice>();
    let runner = start_session(
        session_db,
        Arc::clone(&cache),
        None,
        false,
        Some(tx),
        args.download_dir.clone(),
    )
    .await?;

    runner.wait_connected(Duration::from_secs(30)).await?;
    eprintln!("Listening for incoming WhatsApp messages (Ctrl+C to stop)...");

    let mut out_rx = runner.signals.logged_out_rx.clone();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                eprintln!("\nShutting down...");
                break;
            }
            changed = out_rx.changed() => {
                if changed.is_ok() {
                    if let Some(reason) = out_rx.borrow().clone() {
                        eprintln!("Logged out: {reason}");
                        break;
                    }
                }
            }
            maybe_msg = rx.recv() => {
                let Some(notice) = maybe_msg else {
                    break;
                };
                if args.json {
                    println!("{}", serde_json::to_string(&notice)?);
                } else {
                    let who = if notice.from_me {
                        "me".to_string()
                    } else if !notice.sender_name.is_empty() {
                        format!("{} ({})", notice.sender_name, notice.sender_jid)
                    } else {
                        notice.sender_jid.clone()
                    };
                    let extra = notice
                        .downloaded_file
                        .as_deref()
                        .map(|p| format!(" [saved: {p}]"))
                        .unwrap_or_default();
                    println!("[{}] {} -> {}: {}{}", notice.ts, who, notice.chat_jid, notice.body, extra);
                }
            }
        }
    }

    runner.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_qr_to_unicode_blocks() {
        let out = render_qr_terminal("zapfast-cli-test").unwrap();
        assert!(out.lines().count() >= 5);
        assert!(out.contains('▀') || out.contains('▄') || out.contains('█'));
    }

    #[test]
    fn summarizes_text_and_media_messages() {
        let txt = wa::Message::text("hello world");
        assert_eq!(summarize_wa_message(&txt), "hello world");

        let ext = wa::Message::text_with_context("reply body", wa::ContextInfo::default());
        assert_eq!(summarize_wa_message(&ext), "reply body");

        let empty = wa::Message::default();
        assert_eq!(summarize_wa_message(&empty), "[message]");
    }

    #[test]
    fn resolves_media_kind_sensibly() {
        assert!(matches!(
            resolve_media_kind(MediaKindArg::Auto, "application/zip"),
            MediaKindArg::Doc
        ));
        assert!(matches!(
            resolve_media_kind(MediaKindArg::Auto, "image/png"),
            MediaKindArg::Image
        ));
        assert!(matches!(
            resolve_media_kind(MediaKindArg::Auto, "image/svg+xml"),
            MediaKindArg::Doc
        ));
    }
}
