use crate::api::{ApiError, LichessClient};
use crate::config::{GamesConfig, SpeedDistribution};
use crate::models::{OnlineBot, UserProfile};
use rand::Rng;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tracing::{info, warn};

const CHALLENGE_EXPIRE_SECS: u64 = 5;
const DECLINE_COOLDOWN_SECS: u64 = 4 * 60 * 60; // 4 hours

/// Fine-grained decline filter key:
/// - `(username, Some(speed))` blocks only that time control category (e.g. "bullet") for 4 hours.
/// - `(username, None)` blocks all time controls for that bot (e.g. `nobot`, `rated`, `bot.vsBot.day`).
type DeclineKey = (String, Option<String>);

pub struct Matchmaker {
    pending_challenge_id: Option<String>,
    pending_since: Option<Instant>,
    last_attempt: Option<Instant>,
    rate_limit_until: Option<Instant>,
    declined_until: HashMap<DeclineKey, Instant>,
}

impl Matchmaker {
    pub fn new() -> Self {
        Self {
            pending_challenge_id: None,
            pending_since: None,
            // Defer initial matchmaking by seek_interval_mins so Lichess can deliver ongoing games first
            last_attempt: Some(Instant::now()),
            rate_limit_until: None,
            declined_until: HashMap::new(),
        }
    }

    /// Defers the next outgoing matchmaking attempt after a startup or event-stream reconnect.
    pub fn defer_after_reconnect(&mut self) {
        self.last_attempt = Some(Instant::now());
    }

    pub fn has_pending(&self) -> bool {
        self.pending_challenge_id.is_some()
    }

    /// Returns `true` if `game_id` matched our pending outgoing matchmaking challenge (which is always a BOT).
    pub fn on_challenge_accepted(&mut self, game_id: &str) -> bool {
        if self.pending_challenge_id.as_deref() == Some(game_id) {
            self.pending_challenge_id = None;
            self.pending_since = None;
            return true;
        }
        false
    }

    /// Records a declined outgoing challenge for 4 hours.
    /// Time-control or generic declines only block that specific speed category (`bullet`/`blitz`/`rapid`/`classical`),
    /// while bot-wide declines (`nobot`, `rated`, `casual`, `variant`, `onlybot`) block all speeds.
    pub fn on_challenge_declined(
        &mut self,
        challenge_id: &str,
        opponent: &str,
        speed: &str,
        reason_key: Option<&str>,
    ) {
        if self.pending_challenge_id.as_deref() == Some(challenge_id) {
            self.pending_challenge_id = None;
            self.pending_since = None;
        }
        let reason_lower = reason_key.map(str::to_ascii_lowercase);
        let bot_wide = matches!(
            reason_lower.as_deref(),
            Some("nobot" | "rated" | "casual" | "variant" | "onlybot")
        );
        let key: DeclineKey = if bot_wide || speed.is_empty() {
            (opponent.to_lowercase(), None)
        } else {
            (opponent.to_lowercase(), Some(speed.to_lowercase()))
        };
        let scope = key.1.as_deref().unwrap_or("all");
        info!(
            "Cooldown: skipping {} for [{scope}] for {}h (reason: {})",
            opponent,
            DECLINE_COOLDOWN_SECS / 3600,
            reason_key.unwrap_or("generic")
        );
        self.declined_until.insert(
            key,
            Instant::now() + Duration::from_secs(DECLINE_COOLDOWN_SECS),
        );
    }

    pub fn on_game_finished(&mut self) {
        self.last_attempt = Some(Instant::now());
    }

    fn is_on_cooldown(&self, username: &str, category: &str) -> bool {
        let lower = username.to_lowercase();
        self.declined_until.contains_key(&(lower.clone(), None))
            || self
                .declined_until
                .contains_key(&(lower, Some(category.to_lowercase())))
    }

    /// Periodic tick: cancels expired outgoing challenges and seeks a new bot opponent if eligible.
    pub async fn tick(
        &mut self,
        api: &LichessClient,
        cfg: &GamesConfig,
        profile: &UserProfile,
        active_total: usize,
        active_bots: usize,
    ) {
        if !cfg.auto_matchmaking || !cfg.accept_bot {
            return;
        }

        // Cancel expired pending challenge
        if let (Some(cid), Some(since)) = (&self.pending_challenge_id, self.pending_since) {
            if since.elapsed() >= Duration::from_secs(CHALLENGE_EXPIRE_SECS) {
                info!("Outgoing challenge {cid} expired after {CHALLENGE_EXPIRE_SECS}s, cancelling.");
                api.cancel_challenge(cid).await;
                self.pending_challenge_id = None;
                self.pending_since = None;
            } else {
                return;
            }
        }

        if let Some(until) = self.rate_limit_until {
            if Instant::now() < until {
                return;
            }
            self.rate_limit_until = None;
        }

        // Respect concurrency & reserved human slots
        let max_bot_games = cfg.concurrency.saturating_sub(cfg.reserved_for_humans);
        if active_total >= cfg.concurrency || active_bots >= max_bot_games {
            return;
        }
        if !cfg.seek_during_games && active_total > 0 {
            return;
        }

        let timeout = Duration::from_secs(cfg.seek_interval_mins.max(1) * 60);
        if let Some(last) = self.last_attempt {
            if last.elapsed() < timeout {
                return;
            }
        }

        self.last_attempt = Some(Instant::now());
        let variant = cfg
            .variants
            .first()
            .map(String::as_str)
            .unwrap_or("standard");
        let (base_secs, inc_secs) = choose_time_control(&cfg.speed_distribution);
        let category = game_category(variant, base_secs, inc_secs);

        let my_rating = profile.rating_for(category);
        let (min_rating, max_rating) = rating_bounds(cfg, profile, category);
        let pref = cfg.rating_preference.as_str();
        info!(
            "Matchmaking: seeking {category} ({}+{}) bot in [{min_rating}, {max_rating}] (pref={pref})...",
            base_secs / 60,
            inc_secs
        );

        let online_bots = match api.get_online_bots().await {
            Ok(bots) => bots,
            Err(e) => {
                warn!("Failed to fetch online bots: {e:#}");
                return;
            }
        };

        let now = Instant::now();
        self.declined_until.retain(|_, &mut exp| exp > now);

        let candidates: Vec<(&OnlineBot, i32)> = online_bots
            .iter()
            .filter_map(|b| {
                if b.username.eq_ignore_ascii_case(&profile.username)
                    || self.is_on_cooldown(&b.username, category)
                    || cfg
                        .block_list
                        .iter()
                        .any(|bl| bl.eq_ignore_ascii_case(&b.username))
                {
                    return None;
                }
                let perf = b.perfs.get(category)?;
                if perf.games > 0 && perf.rating >= min_rating && perf.rating <= max_rating {
                    Some((b, perf.rating))
                } else {
                    None
                }
            })
            .collect();

        if candidates.is_empty() {
            info!("No suitable online bots found for {category} in [{min_rating}, {max_rating}].");
            return;
        }

        // Batch-check /api/users/status: prefer idle bots, fall back to busy bots if none are idle
        let names: Vec<&str> = candidates.iter().map(|(b, _)| b.username.as_str()).collect();
        let pool: Vec<(&OnlineBot, i32)> = match api.get_playing_users(&names).await {
            Ok(playing_set) => {
                let idle: Vec<(&OnlineBot, i32)> = candidates
                    .iter()
                    .copied()
                    .filter(|(b, _)| !playing_set.contains(&b.username.to_lowercase()))
                    .collect();
                if idle.is_empty() {
                    info!(
                        "All suitable bots for {category} in [{min_rating}, {max_rating}] are in a game; falling back to busy bot."
                    );
                    candidates
                } else {
                    idle
                }
            }
            Err(e) => {
                warn!("Could not check busy bot status (proceeding anyway): {e:#}");
                candidates
            }
        };

        let target_my_rating = my_rating.unwrap_or((min_rating + max_rating) / 2);
        let (chosen, chosen_rating) = select_weighted_candidate(
            &pool,
            pref,
            min_rating,
            max_rating,
            target_my_rating,
        );

        let rated = cfg.bot_must_be_rated;
        info!(
            "Challenging bot {} ({chosen_rating}) for {category} ({}+{}, {})",
            chosen.username,
            base_secs / 60,
            inc_secs,
            if rated { "rated" } else { "casual" }
        );

        match api
            .create_challenge(&chosen.username, base_secs, inc_secs, variant, rated)
            .await
        {
            Ok(cid) => {
                info!("Created outgoing challenge {cid} against {}", chosen.username);
                self.pending_challenge_id = Some(cid);
                self.pending_since = Some(Instant::now());
            }
            Err(ApiError::RateLimited { retry_after }) => {
                warn!("Matchmaking rate-limited, cooling down {}s", retry_after.as_secs());
                self.rate_limit_until = Some(Instant::now() + retry_after);
            }
            Err(ApiError::Other(e)) => {
                let err_msg = format!("{e:#}");
                warn!("Could not challenge {}: {err_msg}", chosen.username);
                let key = if err_msg.contains("bot.vsBot.day") {
                    (chosen.username.to_lowercase(), None)
                } else {
                    (chosen.username.to_lowercase(), Some(category.to_string()))
                };
                self.declined_until.insert(
                    key,
                    Instant::now() + Duration::from_secs(DECLINE_COOLDOWN_SECS),
                );
            }
        }
    }
}

/// Computes selection weight for a candidate rating inside `[min_rating, max_rating]`.
/// - `"lower"`: strongly prefers ratings near `min_rating`.
/// - `"same"`: strongly prefers ratings closest to `my_rating`.
/// - `"higher"`: strongly prefers ratings near `max_rating`.
/// - `"none"` (or other): uniform weight `1`.
pub fn candidate_weight(
    bot_rating: i32,
    preference: &str,
    min_rating: i32,
    max_rating: i32,
    my_rating: i32,
) -> u64 {
    let span = (max_rating - min_rating).max(1) as u64;
    match preference.to_ascii_lowercase().as_str() {
        "lower" | "low" => {
            let dist = (bot_rating - min_rating).clamp(0, span as i32) as u64;
            9 * (span - dist) + span
        }
        "higher" | "high" => {
            let dist = (max_rating - bot_rating).clamp(0, span as i32) as u64;
            9 * (span - dist) + span
        }
        "same" | "equal" | "close" => {
            let max_dist = (max_rating - my_rating)
                .abs()
                .max((my_rating - min_rating).abs())
                .max(1) as u64;
            let dist = (bot_rating - my_rating).abs().min(max_dist as i32) as u64;
            9 * (max_dist - dist) + max_dist
        }
        _ => 1,
    }
}

fn select_weighted_candidate<'a>(
    candidates: &[(&'a OnlineBot, i32)],
    preference: &str,
    min_rating: i32,
    max_rating: i32,
    my_rating: i32,
) -> (&'a OnlineBot, i32) {
    let weights: Vec<u64> = candidates
        .iter()
        .map(|&(_, r)| candidate_weight(r, preference, min_rating, max_rating, my_rating))
        .collect();
    let total: u64 = weights.iter().sum();
    let mut roll = rand::rng().random_range(0..total.max(1));
    for (idx, &w) in weights.iter().enumerate() {
        if roll < w {
            return candidates[idx];
        }
        roll -= w;
    }
    candidates[candidates.len() - 1]
}

pub fn choose_time_control(dist: &SpeedDistribution) -> (u64, u64) {
    let mut rng = rand::rng();
    let total = dist.bullet + dist.blitz + dist.rapid;
    let roll = if total == 0 {
        0
    } else {
        rng.random_range(0..total)
    };

    if roll < dist.bullet {
        const BULLET: &[(u64, u64)] = &[(60, 1), (60, 2), (120, 1)];
        BULLET[rng.random_range(0..BULLET.len())]
    } else if roll < dist.bullet + dist.blitz {
        const BLITZ: &[(u64, u64)] = &[(180, 1), (180, 2), (180, 3), (300, 1), (300, 2), (300, 3)];
        BLITZ[rng.random_range(0..BLITZ.len())]
    } else {
        const RAPID_BASE: &[u64] = &[600, 720, 900, 1200];
        const RAPID_INC: &[u64] = &[1, 5, 10, 15];
        (
            RAPID_BASE[rng.random_range(0..RAPID_BASE.len())],
            RAPID_INC[rng.random_range(0..RAPID_INC.len())],
        )
    }
}

pub fn game_category(variant: &str, base_secs: u64, inc_secs: u64) -> &'static str {
    if !variant.eq_ignore_ascii_case("standard") {
        return "standard";
    }
    let est = base_secs + 40 * inc_secs;
    if est < 180 {
        "bullet"
    } else if est < 480 {
        "blitz"
    } else if est < 1500 {
        "rapid"
    } else {
        "classical"
    }
}

fn rating_bounds(cfg: &GamesConfig, profile: &UserProfile, category: &str) -> (i32, i32) {
    if let (Some(diff), Some(my_rating)) = (cfg.bot_elo_range, profile.rating_for(category)) {
        return (my_rating - diff, my_rating + diff);
    }
    (600, 4000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_controls_always_have_increment_and_match_weights() {
        let dist = SpeedDistribution { bullet: 40, blitz: 40, rapid: 20 };
        let (mut bullet, mut blitz, mut rapid) = (0usize, 0usize, 0usize);
        for _ in 0..10_000 {
            let (base, inc) = choose_time_control(&dist);
            assert!(inc >= 1, "increment must be >= 1s");
            match game_category("standard", base, inc) {
                "bullet" => bullet += 1,
                "blitz" => blitz += 1,
                _ => rapid += 1,
            }
        }
        assert!((3700..=4300).contains(&bullet), "bullet={bullet}");
        assert!((3700..=4300).contains(&blitz), "blitz={blitz}");
        assert!((1700..=2300).contains(&rapid), "rapid={rapid}");
    }

    #[test]
    fn rating_preference_weights_favor_expected_end() {
        assert!(candidate_weight(2300, "lower", 2300, 2500, 2400) > candidate_weight(2400, "lower", 2300, 2500, 2400));
        assert!(candidate_weight(2400, "lower", 2300, 2500, 2400) > candidate_weight(2500, "lower", 2300, 2500, 2400));

        assert!(candidate_weight(2500, "higher", 2300, 2500, 2400) > candidate_weight(2400, "higher", 2300, 2500, 2400));
        assert!(candidate_weight(2400, "higher", 2300, 2500, 2400) > candidate_weight(2300, "higher", 2300, 2500, 2400));

        assert!(candidate_weight(2400, "same", 2300, 2500, 2400) > candidate_weight(2350, "same", 2300, 2500, 2400));
        assert!(candidate_weight(2350, "same", 2300, 2500, 2400) > candidate_weight(2300, "same", 2300, 2500, 2400));
        assert_eq!(candidate_weight(2350, "same", 2300, 2500, 2400), candidate_weight(2450, "same", 2300, 2500, 2400));
    }

    #[test]
    fn fine_grained_decline_memory_is_per_time_control() {
        let mut mm = Matchmaker::new();
        mm.on_challenge_declined("c1", "BotA", "bullet", Some("timeControl"));
        assert!(mm.is_on_cooldown("BotA", "bullet"));
        assert!(!mm.is_on_cooldown("BotA", "blitz"));
        assert!(!mm.is_on_cooldown("BotA", "rapid"));

        mm.on_challenge_declined("c2", "BotB", "bullet", Some("nobot"));
        assert!(mm.is_on_cooldown("BotB", "bullet"));
        assert!(mm.is_on_cooldown("BotB", "blitz"));
        assert!(mm.is_on_cooldown("BotB", "rapid"));
    }
}
