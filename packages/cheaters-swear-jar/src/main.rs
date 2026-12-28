mod laya;

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::{Context as _, Result, ensure};
use serenity::all::{
    ChannelId, CreateMessage, EditMember, EmojiId, GuildId, MessageId, MessageUpdateEvent,
    ReactionType, Timestamp, UserId,
};
use serenity::async_trait;
use serenity::model::channel::Message;
use serenity::model::gateway::Ready;
use serenity::prelude::*;
use tokio::signal::unix::{SignalKind, signal};
use tracing::{debug, error, info, instrument};
use tracing_subscriber::EnvFilter;

use crate::laya::LayaClassifier;

const GIFS_RAW: &str = include_str!("gifs");
const USERS_RAW: &str = include_str!("users");

/// Guild where anti-SGA GIF reactions are enabled.
const SGA_GUILD_ID: GuildId = GuildId::new(316_738_004_335_067_139);
/// Custom emoji used to react to tracked anti-SGA propaganda GIFs.
const ANTI_SGA_EMOJI_ID: EmojiId = EmojiId::new(1_171_493_411_270_967_447);

/// Default Laya `noul` probability threshold required to count a message as profanity.
const DEFAULT_PROFANITY_THRESHOLD: f32 = 0.7;
/// Default ONNX Runtime intra-op CPU threads for Laya inference.
const DEFAULT_LAYA_INTRA_THREADS: usize = 4;
/// Number of profane messages from a user in a guild before issuing a timeout.
const SWEAR_LIMIT: u8 = 3;
/// Timeout duration applied when a user reaches `SWEAR_LIMIT` (5 minutes).
const TIMEOUT_DURATION_SECS: i64 = 300;

fn parse_gifs(raw: &str) -> HashSet<&str> {
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect()
}

fn parse_users(raw: &str) -> Result<HashSet<UserId>> {
    raw.lines()
        .enumerate()
        .filter_map(|(idx, line)| {
            let trimmed = line.trim();
            (!trimmed.is_empty()).then_some((idx + 1, trimmed))
        })
        .map(|(line_no, raw_id)| {
            let id = raw_id
                .parse::<u64>()
                .with_context(|| format!("invalid Discord user ID {raw_id:?} on line {line_no}"))?;
            Ok(UserId::new(id))
        })
        .collect()
}

fn read_trimmed_secret_env(var_name: &str) -> Result<String> {
    let path =
        env::var(var_name).with_context(|| format!("missing environment variable {var_name}"))?;
    let content = fs::read_to_string(&path)
        .with_context(|| format!("failed to read {var_name} from {path}"))?;
    let trimmed = content.trim().to_owned();
    ensure!(
        !trimmed.is_empty(),
        "secret file at {path} ({var_name}) is empty"
    );
    Ok(trimmed)
}

fn parse_profanity_threshold() -> Result<f32> {
    let Ok(raw) = env::var("PROFANITY_THRESHOLD") else {
        return Ok(DEFAULT_PROFANITY_THRESHOLD);
    };
    let value = raw
        .trim()
        .parse::<f32>()
        .with_context(|| format!("invalid PROFANITY_THRESHOLD {raw:?}"))?;
    ensure!(
        value.is_finite() && value > 0.0 && value <= 1.0,
        "PROFANITY_THRESHOLD must be in (0.0, 1.0], got {value}"
    );
    Ok(value)
}

fn parse_intra_threads() -> Result<usize> {
    let Ok(raw) = env::var("LAYA_INTRA_THREADS") else {
        return Ok(DEFAULT_LAYA_INTRA_THREADS);
    };
    let value = raw
        .trim()
        .parse::<usize>()
        .with_context(|| format!("invalid LAYA_INTRA_THREADS {raw:?}"))?;
    ensure!(
        value > 0,
        "LAYA_INTRA_THREADS must be positive, got {value}"
    );
    Ok(value)
}

#[derive(Debug, Default)]
struct UserSwearState {
    count: u8,
    timeout_in_flight: bool,
}

#[derive(Debug)]
struct TimeoutPermit<'a> {
    tracker: &'a SwearTracker,
    key: (GuildId, UserId),
    committed: bool,
}

impl TimeoutPermit<'_> {
    /// Marks the Discord timeout as applied and resets the user's swear count.
    fn commit(mut self) {
        let mut states = self
            .tracker
            .states
            .lock()
            .expect("swear tracker mutex poisoned");
        states.remove(&self.key);
        drop(states);
        self.committed = true;
    }
}

impl Drop for TimeoutPermit<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        // Preserve the accumulated count when edit_member fails or the task is cancelled.
        if let Ok(mut states) = self.tracker.states.lock()
            && let Some(state) = states.get_mut(&self.key)
        {
            state.timeout_in_flight = false;
        }
    }
}

#[derive(Debug)]
enum SwearOutcome<'a> {
    Counted,
    TimeoutInFlight,
    TimeoutDue(TimeoutPermit<'a>),
}

#[derive(Debug)]
struct SwearTracker {
    states: Mutex<HashMap<(GuildId, UserId), UserSwearState>>,
}

impl SwearTracker {
    fn new() -> Self {
        Self {
            states: Mutex::new(HashMap::new()),
        }
    }

    /// Records a swear for `(guild_id, user_id)`.
    ///
    /// Returns a `TimeoutPermit` once the user reaches `SWEAR_LIMIT`; the count is only reset
    /// when `TimeoutPermit::commit` is called after Discord accepts the timeout.
    fn record_swear(&self, guild_id: GuildId, user_id: UserId) -> SwearOutcome<'_> {
        let key = (guild_id, user_id);
        let mut states = self.states.lock().expect("swear tracker mutex poisoned");
        let state = states.entry(key).or_default();
        state.count = state.count.saturating_add(1);
        if state.count < SWEAR_LIMIT {
            return SwearOutcome::Counted;
        }
        if state.timeout_in_flight {
            return SwearOutcome::TimeoutInFlight;
        }
        state.timeout_in_flight = true;
        drop(states);
        SwearOutcome::TimeoutDue(TimeoutPermit {
            tracker: self,
            key,
            committed: false,
        })
    }
}

struct IncomingMessage<'a> {
    guild_id: GuildId,
    channel_id: ChannelId,
    message_id: MessageId,
    author_id: UserId,
    content: &'a str,
}

struct Bot {
    classifier: LayaClassifier,
    gifs: HashSet<&'static str>,
    tracked_users: HashSet<UserId>,
    swear_tracker: SwearTracker,
    profanity_threshold: f32,
}

impl Bot {
    async fn check_message(&self, ctx: &Context, msg: IncomingMessage<'_>) {
        if msg.guild_id == SGA_GUILD_ID && self.gifs.contains(msg.content) {
            match msg
                .channel_id
                .create_reaction(ctx, msg.message_id, ReactionType::from(ANTI_SGA_EMOJI_ID))
                .await
            {
                Ok(()) => debug!("Reacted to message with anti-SGA emoji."),
                Err(error) => error!(?error, "Failed to react to GIF message."),
            }
        }

        if !self.tracked_users.contains(&msg.author_id) {
            return;
        }

        let score = match self
            .classifier
            .score_profanity(msg.content.to_owned())
            .await
        {
            Ok(score) => score,
            Err(error) => {
                error!(?error, "Laya profanity analysis failed.");
                return;
            }
        };

        if score < self.profanity_threshold {
            debug!(profanity_score = score, "Profanity score below threshold.");
            return;
        }

        match msg
            .channel_id
            .create_reaction(ctx, msg.message_id, ReactionType::from('‼'))
            .await
        {
            Ok(()) => debug!(
                profanity_score = score,
                "Reacted to message with profanity."
            ),
            Err(error) => error!(?error, "Failed to react to profane message."),
        }

        let SwearOutcome::TimeoutDue(permit) =
            self.swear_tracker.record_swear(msg.guild_id, msg.author_id)
        else {
            return;
        };

        let timeout_end = Timestamp::now().unix_timestamp() + TIMEOUT_DURATION_SECS;
        let timeout_end_time = match Timestamp::from_unix_timestamp(timeout_end) {
            Ok(timestamp) => timestamp,
            Err(error) => {
                error!(
                    ?error,
                    timeout_end, "Failed to construct timeout timestamp."
                );
                return;
            }
        };

        let edit = EditMember::new().disable_communication_until_datetime(timeout_end_time);
        match msg.guild_id.edit_member(ctx, msg.author_id, edit).await {
            Ok(_) => {
                permit.commit();
                debug!("Timed out member for swearing too many times.");
            }
            Err(error) => {
                error!(?error, "Failed to timeout member.");
                return;
            }
        }

        let reply = CreateMessage::new()
            .content("Stop swearing. You need a 5-minute timeout.")
            .reference_message((msg.channel_id, msg.message_id));
        match msg.channel_id.send_message(ctx, reply).await {
            Ok(_) => debug!("Replied to timed-out profane message."),
            Err(error) => error!(?error, "Failed to reply to profane message."),
        }
    }
}

#[async_trait]
impl EventHandler for Bot {
    async fn ready(&self, _ctx: Context, ready: Ready) {
        info!(
            bot_user = %ready.user.name,
            guild_count = ready.guilds.len(),
            "Bot is ready."
        );
    }

    #[instrument(skip_all, fields(author_id = %msg.author.id, guild_id = ?msg.guild_id))]
    async fn message(&self, ctx: Context, msg: Message) {
        if msg.author.bot {
            return;
        }
        let Some(guild_id) = msg.guild_id else {
            debug!("Message not from guild.");
            return;
        };
        let content = msg.content.trim();
        if content.is_empty() {
            return;
        }

        self.check_message(
            &ctx,
            IncomingMessage {
                guild_id,
                channel_id: msg.channel_id,
                message_id: msg.id,
                author_id: msg.author.id,
                content,
            },
        )
        .await;
    }

    #[instrument(skip_all, fields(message_id = %event.id, guild_id = ?event.guild_id))]
    async fn message_update(
        &self,
        ctx: Context,
        old_if_available: Option<Message>,
        new: Option<Message>,
        event: MessageUpdateEvent,
    ) {
        let Some(guild_id) = event.guild_id else {
            return;
        };
        let Some(author) = event
            .author
            .as_ref()
            .or_else(|| new.as_ref().map(|m| &m.author))
            .or_else(|| old_if_available.as_ref().map(|m| &m.author))
        else {
            return;
        };
        if author.bot {
            return;
        }
        let Some(content) = event
            .content
            .as_deref()
            .or_else(|| new.as_ref().map(|m| m.content.as_str()))
            .map(str::trim)
            .filter(|c| !c.is_empty())
        else {
            return;
        };

        self.check_message(
            &ctx,
            IncomingMessage {
                guild_id,
                channel_id: event.channel_id,
                message_id: event.id,
                author_id: author.id,
                content,
            },
        )
        .await;
    }
}

async fn shutdown_signal() {
    let mut sigterm = match signal(SignalKind::terminate()) {
        Ok(sig) => Some(sig),
        Err(error) => {
            error!(?error, "Failed to install SIGTERM handler.");
            None
        }
    };

    tokio::select! {
        result = tokio::signal::ctrl_c() => {
            if let Err(error) = result {
                error!(?error, "Failed waiting for SIGINT.");
            } else {
                info!("Received SIGINT, shutting down.");
            }
        }
        () = async {
            if let Some(ref mut stream) = sigterm {
                stream.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {
            info!("Received SIGTERM, shutting down.");
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let discord_token = read_trimmed_secret_env("DISCORD_TOKEN_PATH")?;
    let model_dir = PathBuf::from(
        env::var("LAYA_MODEL_DIR").context("missing environment variable LAYA_MODEL_DIR")?,
    );
    let profanity_threshold = parse_profanity_threshold()?;
    let intra_threads = parse_intra_threads()?;

    let gifs = parse_gifs(GIFS_RAW);
    let tracked_users = parse_users(USERS_RAW)?;

    let model_rev_dir = laya::ensure_model_artifacts(&model_dir).await?;
    let classifier =
        tokio::task::spawn_blocking(move || LayaClassifier::load(&model_rev_dir, intra_threads))
            .await
            .context("Laya model loader task panicked")??;

    let bot = Bot {
        classifier,
        gifs,
        tracked_users,
        swear_tracker: SwearTracker::new(),
        profanity_threshold,
    };

    let intents = serenity::model::gateway::GatewayIntents::non_privileged()
        | serenity::model::gateway::GatewayIntents::MESSAGE_CONTENT;

    let mut client = Client::builder(discord_token, intents)
        .event_handler(bot)
        .await
        .context("failed to create Discord client")?;

    let shard_manager = client.shard_manager.clone();
    let shutdown_task = tokio::spawn(async move {
        shutdown_signal().await;
        shard_manager.shutdown_all().await;
    });

    let start_result = client
        .start()
        .await
        .context("Discord client exited with error");
    shutdown_task.abort();
    if let Err(error) = start_result {
        error!(?error, "Discord client failed.");
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_users_parse_cleanly() {
        let users = parse_users(USERS_RAW).expect("bundled src/users should parse");
        assert!(!users.is_empty());
    }

    #[test]
    fn parse_users_rejects_malformed_lines_and_skips_blanks() {
        let users = parse_users("\n 12345 \n\n67890\n").expect("valid IDs should parse");
        assert_eq!(users.len(), 2);
        assert!(users.contains(&UserId::new(12_345)));
        assert!(users.contains(&UserId::new(67_890)));

        let err = parse_users("12345\nnot-a-number\n").expect_err("invalid ID should fail");
        assert!(err.to_string().contains("line 2"));
    }

    #[test]
    fn bundled_gifs_parse_without_blanks() {
        let gifs = parse_gifs(GIFS_RAW);
        assert!(!gifs.is_empty());
        assert!(gifs.iter().all(|g| !g.is_empty() && *g == g.trim()));
    }

    #[test]
    fn swear_tracker_counts_preserves_on_failure_and_resets_on_commit() {
        let tracker = SwearTracker::new();
        let guild_a = GuildId::new(1);
        let guild_b = GuildId::new(2);
        let user_1 = UserId::new(10);
        let user_2 = UserId::new(20);

        assert!(matches!(
            tracker.record_swear(guild_a, user_1),
            SwearOutcome::Counted
        ));
        assert!(matches!(
            tracker.record_swear(guild_a, user_1),
            SwearOutcome::Counted
        ));
        // Different guild and user are tracked independently.
        assert!(matches!(
            tracker.record_swear(guild_b, user_1),
            SwearOutcome::Counted
        ));
        assert!(matches!(
            tracker.record_swear(guild_a, user_2),
            SwearOutcome::Counted
        ));

        // Third swear returns a permit; concurrent swear does not double-trigger.
        let SwearOutcome::TimeoutDue(failed_permit) = tracker.record_swear(guild_a, user_1) else {
            panic!("expected timeout permit on 3rd swear");
        };
        assert!(matches!(
            tracker.record_swear(guild_a, user_1),
            SwearOutcome::TimeoutInFlight
        ));

        // Dropping the permit without commit (e.g. edit_member failure) keeps count at SWEAR_LIMIT.
        drop(failed_permit);
        let SwearOutcome::TimeoutDue(retry_permit) = tracker.record_swear(guild_a, user_1) else {
            panic!("expected retry timeout permit after failed timeout");
        };

        // Only committing after edit_member succeeds resets the count.
        retry_permit.commit();
        assert!(matches!(
            tracker.record_swear(guild_a, user_1),
            SwearOutcome::Counted
        ));
    }
}
