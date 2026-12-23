use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

/// Headless CLI companion client matching ZapFast's whatsapp-rust architecture.
#[derive(Debug, Parser)]
#[command(name = "zapfast-cli", version, about)]
pub struct Cli {
    /// Path to whatsapp-rust SQLite session store (default: $XDG_STATE_HOME/zapfast-cli/session.db)
    #[arg(long, global = true, env = "ZAPFAST_CLI_DB")]
    pub db: Option<PathBuf>,

    /// Path to local chat/contact index SQLite cache (default: sibling cli_cache.db beside --db)
    #[arg(long, global = true, env = "ZAPFAST_CLI_CACHE")]
    pub cache: Option<PathBuf>,

    /// Reuse an existing ZapFast desktop account's session.db (requires desktop ZapFast to be stopped)
    #[arg(long, global = true, num_args = 0..=1, default_missing_value = "1", value_name = "ACCOUNT_ID")]
    pub use_zapfast_session: Option<String>,

    /// Enable verbose whatsapp-rust protocol logging
    #[arg(short, long, global = true)]
    pub verbose: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Link this CLI as a WhatsApp companion device via terminal QR code or 8-char pair code
    Link(LinkArgs),

    /// Show current session identity, local cache stats, and desktop ZapFast GUI status
    Status(StatusArgs),

    /// Connect briefly to refresh participating groups, contacts, and pending offline sync
    Sync(SyncArgs),

    /// List contacts and LID-PN mappings known locally
    Contacts(ListArgs),

    /// List WhatsApp groups (cached locally or refreshed live with --refresh)
    Groups(GroupsArgs),

    /// List synced conversations ordered by most recent activity
    Chats(ChatsArgs),

    /// Show cached messages for a chat/contact/group
    History(HistoryArgs),

    /// Send a text message to a phone number, JID, wa.me URL, or unique contact/group name
    Send(SendArgs),

    /// Upload and send a document, image, video, or audio file
    SendFile(SendFileArgs),

    /// Stream live incoming messages (optionally JSONL and/or downloading media)
    Listen(ListenArgs),

    /// Forward a target (or launch/focus) on the ZapFast desktop GUI
    Gui(GuiArgs),

    /// Quit the running ZapFast desktop GUI (`zapfast quit`)
    GuiQuit,

    /// Reload custom themes in the running ZapFast desktop GUI (`zapfast reload-themes`)
    GuiReloadThemes,
}

#[derive(Debug, Args)]
pub struct LinkArgs {
    /// Phone number with country code (no + or spaces) to generate an 8-char pairing code alongside QR
    #[arg(short, long)]
    pub phone: Option<String>,

    /// Optional custom 8-character alphanumeric pairing code (requires --phone)
    #[arg(short, long)]
    pub code: Option<String>,

    /// Seconds to stay connected after pairing to absorb initial HistorySync & contacts (0 = return immediately)
    #[arg(long, default_value_t = 12)]
    pub wait_sync: u64,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Emit machine-readable JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct SyncArgs {
    /// Seconds to wait after connecting to absorb HistorySync & contact updates
    #[arg(long, default_value_t = 8)]
    pub seconds: u64,

    /// Suppress non-error progress lines
    #[arg(short, long)]
    pub quiet: bool,
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// Case-insensitive filter substring (name, phone number, or JID)
    #[arg(short, long)]
    pub query: Option<String>,

    /// Emit JSON array
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct GroupsArgs {
    /// Case-insensitive filter substring (subject or JID)
    #[arg(short, long)]
    pub query: Option<String>,

    /// Connect to WhatsApp and refresh group list from the server
    #[arg(short, long)]
    pub refresh: bool,

    /// Emit JSON array
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct ChatsArgs {
    /// Case-insensitive filter substring (chat name or JID)
    #[arg(short, long)]
    pub query: Option<String>,

    /// Maximum number of chats to show
    #[arg(short, long, default_value_t = 30)]
    pub limit: usize,

    /// Emit JSON array
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct HistoryArgs {
    /// Target contact name, group name, phone number, JID, or wa.me link
    pub target: String,

    /// Maximum messages to show
    #[arg(short, long, default_value_t = 30)]
    pub limit: usize,

    /// Emit JSON array
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct SendArgs {
    /// Target phone number, JID, wa.me/whatsapp:// link, or unique cached contact/group name
    pub target: String,

    /// Message text to send (pass `-` to read from stdin)
    #[arg(required = true)]
    pub message: Vec<String>,

    /// Emit JSON summary of the sent message
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum MediaKindArg {
    Auto,
    Doc,
    Image,
    Video,
    Audio,
}

#[derive(Debug, Args)]
pub struct SendFileArgs {
    /// Target phone number, JID, wa.me/whatsapp:// link, or unique cached contact/group name
    pub target: String,

    /// Local file to encrypt, upload, and send
    pub file: PathBuf,

    /// Optional caption text
    #[arg(short, long)]
    pub caption: Option<String>,

    /// Override attachment type (default: infer document/image/video/audio from MIME/extension)
    #[arg(long = "as", value_enum, default_value_t = MediaKindArg::Auto)]
    pub kind: MediaKindArg,

    /// Override file name shown to recipient (for document attachments)
    #[arg(long)]
    pub name: Option<String>,

    /// Mark audio attachment as a push-to-talk voice note
    #[arg(long)]
    pub ptt: bool,

    /// Emit JSON summary of the sent message
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct ListenArgs {
    /// Emit one JSON object per event (JSONL)
    #[arg(long)]
    pub json: bool,

    /// Download incoming attachments up to 100 MiB into this directory
    #[arg(long)]
    pub download_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct GuiArgs {
    /// Optional phone number, wa.me URL, or whatsapp:// URI to open in ZapFast desktop
    pub target: Option<String>,
}
