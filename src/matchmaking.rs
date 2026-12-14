use crate::api::{ApiError, LichessClient};
use crate::config::{GamesConfig, MatchmakingTimeControls, SpeedDistribution};
use crate::models::{OnlineBot, UserProfile};
use rand::Rng;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tracing::{info, warn};

const CHALLENGE_EXPIRE_SECS: u64 = 10;
const DECLINE_COOLDOWN_SECS: u64 = 4 * 60 * 60; // 4 hours for hard declines
const LATER_COOLDOWN_SECS: u64 = 5 * 60; // 5 minutes for "later" / unanswered timeout
const RECENT_OPPONENT_COOLDOWN_SECS: u64 = 15 * 60; // 15 minutes deprioritization for recent opponents
const RETRY_DELAY_SECS: u64 = 5; // Minimum pause between outgoing challenge attempts
const EMPTY_POOL_RETRY_SECS: u64 = 30; // Pause when no suitable bots are online
const RECONNECT_GRACE_SECS: u64 = 15; // Grace period on startup/reconnect so ongoing games sync first

/// Fine-grained decline filter key:
/// - `(username, Some("base+inc"))` blocks only that exact time control (e.g. `"60+1"`, `"180+2"`).
/// - `(username, None)` blocks all time controls for that bot (e.g. `nobot`, `rated`, `later`, `bot.vsBot.day`).
type DeclineKey = (String, Option<String>);

pub struct Matchmaker {
    pending_challenge_id: Option<String>,
    pending_opponent: Option<String>,
    pending_since: Option<Instant>,
    next_attempt_at: Instant,
    rate_limit_until: Option<Instant>,
    declined_until: HashMap<DeclineKey, Instant>,
    recent_opponents: HashMap<String, Instant>,
}

impl Matchmaker {
    pub fn new() -> Self {
        Self {
            pending_challenge_id: None,
            pending_opponent: None,
            pending_since: None,
            // Brief startup grace period so Lichess can deliver any ongoing games first
            next_attempt_at: Instant::now() + Duration::from_secs(RECONNECT_GRACE_SECS),
            rate_limit_until: None,
            declined_until: HashMap::new(),
            recent_opponents: HashMap::new(),
        }
    }

    /// Defers the next outgoing matchmaking attempt after a startup or event-stream reconnect.
    pub fn defer_after_reconnect(&mut self) {
        self.next_attempt_at = Instant::now() + Duration::from_secs(RECONNECT_GRACE_SECS);
    }

    pub fn has_pending(&self) -> bool {
        self.pending_challenge_id.is_some()
    }

    /// Returns `Some(opponent_name)` if `game_id` matched our pending outgoing matchmaking challenge (always a BOT).
    pub fn on_challenge_accepted(&mut self, game_id: &str) -> Option<String> {
        if self.pending_challenge_id.as_deref() == Some(game_id) {
            self.pending_challenge_id = None;
            self.pending_since = None;
            return Some(self.pending_opponent.take().unwrap_or_default());
        }
        None
    }

    /// Records a declined outgoing challenge:
    /// - `"later"` -> 5-minute bot-wide cooldown (opponent's queue is temporarily full).
    /// - `"nobot"`, `"rated"`, `"casual"`, `"variant"`, `"onlybot"` -> 4-hour bot-wide cooldown.
    /// - Other / time-control declines -> 4-hour cooldown for that exact `base+inc` pair only.
    pub fn on_challenge_declined(
        &mut self,
        challenge_id: &str,
        opponent: &str,
        tc_key: Option<&str>,
        reason_key: Option<&str>,
    ) {
        if self.pending_challenge_id.as_deref() == Some(challenge_id) {
            self.pending_challenge_id = None;
            self.pending_opponent = None;
            self.pending_since = None;
            self.next_attempt_at = Instant::now() + Duration::from_secs(RETRY_DELAY_SECS);
        }
        let reason_lower = reason_key.map(str::to_ascii_lowercase);
        let is_later = reason_lower.as_deref() == Some("later");
        let bot_wide = is_later
            || matches!(
                reason_lower.as_deref(),
                Some("nobot" | "rated" | "casual" | "variant" | "onlybot")
            );
        let key: DeclineKey = if bot_wide {
            (opponent.to_lowercase(), None)
        } else {
            (opponent.to_lowercase(), tc_key.filter(|s| !s.is_empty()).map(str::to_string))
        };
        let cooldown_secs = if is_later {
            LATER_COOLDOWN_SECS
        } else {
            DECLINE_COOLDOWN_SECS
        };
        let scope = key.1.as_deref().unwrap_or("all");
        let dur_label = if cooldown_secs >= 3600 {
            format!("{}h", cooldown_secs / 3600)
        } else {
            format!("{}m", cooldown_secs / 60)
        };
        info!(
            "Cooldown: skipping {} for [{scope}] for {dur_label} (reason: {})",
            opponent,
            reason_key.unwrap_or("generic")
        );
        self.declined_until
            .insert(key, Instant::now() + Duration::from_secs(cooldown_secs));
    }

    pub fn on_game_finished(&mut self, opponent: Option<&str>) {
        if let Some(name) = opponent {
            if !name.is_empty() {
                self.recent_opponents.insert(
                    name.to_lowercase(),
                    Instant::now() + Duration::from_secs(RECENT_OPPONENT_COOLDOWN_SECS),
                );
            }
        }
        self.next_attempt_at = Instant::now() + Duration::from_secs(RETRY_DELAY_SECS);
    }

    fn is_on_cooldown(&self, username: &str, tc_key: &str) -> bool {
        let lower = username.to_lowercase();
        self.declined_until.contains_key(&(lower.clone(), None))
            || self
                .declined_until
                .contains_key(&(lower, Some(tc_key.to_string())))
    }

    fn is_recent_opponent(&self, username: &str) -> bool {
        self.recent_opponents.contains_key(&username.to_lowercase())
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

        // Cancel expired pending challenge and put unresponsive bot on a 5m cooldown
        if let (Some(cid), Some(since)) = (&self.pending_challenge_id, self.pending_since) {
            if since.elapsed() >= Duration::from_secs(CHALLENGE_EXPIRE_SECS) {
                info!("Outgoing challenge {cid} expired after {CHALLENGE_EXPIRE_SECS}s, cancelling.");
                api.cancel_challenge(cid).await;
                if let Some(opp) = self.pending_opponent.take() {
                    info!(
                        "Cooldown: skipping {opp} for [all] for {}m (reason: no response)",
                        LATER_COOLDOWN_SECS / 60
                    );
                    self.declined_until.insert(
                        (opp.to_lowercase(), None),
                        Instant::now() + Duration::from_secs(LATER_COOLDOWN_SECS),
                    );
                }
                self.pending_challenge_id = None;
                self.pending_since = None;
                self.next_attempt_at = Instant::now() + Duration::from_secs(RETRY_DELAY_SECS);
            }
            return;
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

        if Instant::now() < self.next_attempt_at {
            return;
        }

        self.next_attempt_at = Instant::now() + Duration::from_secs(RETRY_DELAY_SECS);
        let variant = cfg
            .variants
            .first()
            .map(String::as_str)
            .unwrap_or("standard");
        let (base_secs, inc_secs) =
            choose_time_control(&cfg.speed_distribution, &cfg.matchmaking_time_controls);
        let tc_key = format!("{base_secs}+{inc_secs}");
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
                self.next_attempt_at = Instant::now() + Duration::from_secs(EMPTY_POOL_RETRY_SECS);
                return;
            }
        };

        let now = Instant::now();
        self.declined_until.retain(|_, &mut exp| exp > now);
        self.recent_opponents.retain(|_, &mut exp| exp > now);

        let candidates: Vec<(&OnlineBot, i32)> = online_bots
            .iter()
            .filter_map(|b| {
                if b.username.eq_ignore_ascii_case(&profile.username)
                    || self.is_on_cooldown(&b.username, &tc_key)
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
            self.next_attempt_at = Instant::now() + Duration::from_secs(EMPTY_POOL_RETRY_SECS);
            return;
        }

        // Deprioritize opponents played in the last 15m: only fall back to them if no fresh bots exist
        let fresh_candidates: Vec<(&OnlineBot, i32)> = candidates
            .iter()
            .copied()
            .filter(|(b, _)| !self.is_recent_opponent(&b.username))
            .collect();
        let active_candidates = if fresh_candidates.is_empty() {
            info!(
                "All suitable bots for {category} in [{min_rating}, {max_rating}] were played recently; allowing rematch."
            );
            candidates
        } else {
            fresh_candidates
        };

        // Batch-check /api/users/status: prefer idle bots, fall back to busy bots if none are idle
        let names: Vec<&str> = active_candidates.iter().map(|(b, _)| b.username.as_str()).collect();
        let pool: Vec<(&OnlineBot, i32)> = match api.get_playing_users(&names).await {
            Ok(playing_set) => {
                let idle: Vec<(&OnlineBot, i32)> = active_candidates
                    .iter()
                    .copied()
                    .filter(|(b, _)| !playing_set.contains(&b.username.to_lowercase()))
                    .collect();
                if idle.is_empty() {
                    info!(
                        "All suitable bots for {category} in [{min_rating}, {max_rating}] are in a game; falling back to busy bot."
                    );
                    active_candidates
                } else {
                    idle
                }
            }
            Err(e) => {
                warn!("Could not check busy bot status (proceeding anyway): {e:#}");
                active_candidates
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
                self.pending_opponent = Some(chosen.username.clone());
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
                    (chosen.username.to_lowercase(), Some(tc_key))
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

pub fn parse_tc_preset(preset: &str) -> Option<(u64, u64)> {
    let (base_str, inc_str) = preset.trim().split_once('+')?;
    let base_mins: f64 = base_str.trim().parse().ok()?;
    let inc_secs: u64 = inc_str.trim().parse().ok()?;
    if !base_mins.is_finite() || base_mins <= 0.0 {
        return None;
    }
    Some(((base_mins * 60.0).round() as u64, inc_secs))
}

fn pick_from_presets(presets: &[String], fallback: &[(u64, u64)], rng: &mut impl Rng) -> (u64, u64) {
    let parsed: Vec<(u64, u64)> = presets.iter().filter_map(|s| parse_tc_preset(s)).collect();
    if !parsed.is_empty() {
        parsed[rng.random_range(0..parsed.len())]
    } else {
        fallback[rng.random_range(0..fallback.len())]
    }
}

pub fn choose_time_control(dist: &SpeedDistribution, tcs: &MatchmakingTimeControls) -> (u64, u64) {
    let mut rng = rand::rng();
    let total = dist.bullet + dist.blitz + dist.rapid + dist.classical;
    let roll = if total == 0 {
        0
    } else {
        rng.random_range(0..total)
    };

    if roll < dist.bullet {
        const FALLBACK: &[(u64, u64)] = &[(60, 1), (120, 1)];
        pick_from_presets(&tcs.bullet, FALLBACK, &mut rng)
    } else if roll < dist.bullet + dist.blitz {
        const FALLBACK: &[(u64, u64)] = &[(180, 1), (180, 2), (300, 2), (300, 3)];
        pick_from_presets(&tcs.blitz, FALLBACK, &mut rng)
    } else if roll < dist.bullet + dist.blitz + dist.rapid {
        const FALLBACK: &[(u64, u64)] = &[(600, 5), (600, 10), (900, 10)];
        pick_from_presets(&tcs.rapid, FALLBACK, &mut rng)
    } else {
        const FALLBACK: &[(u64, u64)] = &[(900, 15), (1200, 10), (1200, 15)];
        pick_from_presets(&tcs.classical, FALLBACK, &mut rng)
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
        let dist = SpeedDistribution {
            bullet: 40,
            blitz: 40,
            rapid: 15,
            classical: 5,
        };
        let tcs = MatchmakingTimeControls::default();
        let (mut bullet, mut blitz, mut rapid, mut classical) = (0usize, 0usize, 0usize, 0usize);
        for _ in 0..10_000 {
            let (base, inc) = choose_time_control(&dist, &tcs);
            assert!(inc >= 1, "increment must be >= 1s");
            match game_category("standard", base, inc) {
                "bullet" => bullet += 1,
                "blitz" => blitz += 1,
                "rapid" => rapid += 1,
                _ => classical += 1,
            }
        }
        assert!((3700..=4300).contains(&bullet), "bullet={bullet}");
        assert!((3700..=4300).contains(&blitz), "blitz={blitz}");
        assert!((1200..=1800).contains(&rapid), "rapid={rapid}");
        assert!((300..=700).contains(&classical), "classical={classical}");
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
        mm.on_challenge_declined("c1", "BotA", Some("60+1"), Some("timeControl"));
        assert!(mm.is_on_cooldown("BotA", "60+1"));
        assert!(!mm.is_on_cooldown("BotA", "60+2"));
        assert!(!mm.is_on_cooldown("BotA", "180+2"));

        mm.on_challenge_declined("c2", "BotB", Some("60+1"), Some("nobot"));
        assert!(mm.is_on_cooldown("BotB", "60+1"));
        assert!(mm.is_on_cooldown("BotB", "180+2"));
        assert!(mm.is_on_cooldown("BotB", "600+5"));
    }
}
