use crate::api::LichessClient;
use crate::uci::SearchResult;
use tracing::info;

const MAX_CHAT_LEN: usize = 140;

pub struct ChatContext<'a> {
    pub game_id: &'a str,
    pub game_url: &'a str,
    pub my_username: &'a str,
    pub engine_name: &'a str,
    pub bot_is_white: bool,
    pub expose_eval_to_opponent: bool,
    pub last_search: Option<&'a SearchResult>,
}

/// Evaluates an incoming chat command and spawns a non-blocking HTTP reply if needed
/// so chat I/O adds zero latency to engine search/moves.
pub fn handle_chat_line(
    api: &LichessClient,
    ctx: &ChatContext<'_>,
    room: &str,
    username: &str,
    text: &str,
) {
    info!("*** {} [{room}] {username}: {text}", ctx.game_url);

    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix('!') else {
        return;
    };
    let cmd = rest.trim().to_lowercase();
    let from_self = username.eq_ignore_ascii_case(ctx.my_username);
    let can_see_eval = from_self || room == "spectator" || ctx.expose_eval_to_opponent;

    let reply = if cmd == "help" || cmd == "commands" {
        Some("Supported commands: !name, !eval (or any text starting with !eval), !pv".to_string())
    } else if cmd == "name" {
        Some(format!(
            "{} running {} (LichessBotOnRust v{})",
            ctx.my_username,
            ctx.engine_name,
            env!("CARGO_PKG_VERSION")
        ))
    } else if cmd.starts_with("eval") {
        if can_see_eval {
            Some(
                ctx.last_search
                    .map(|s| s.format_chat_eval(ctx.bot_is_white))
                    .unwrap_or_else(|| "No evaluation available yet.".to_string()),
            )
        } else {
            Some("I don't tell that to my opponent, sorry.".to_string())
        }
    } else if cmd == "pv" {
        if can_see_eval {
            let pv_reply = ctx
                .last_search
                .and_then(|s| s.pv.as_deref())
                .map(|pv| truncate_chat(&format!("PV: {pv}"), MAX_CHAT_LEN))
                .unwrap_or_else(|| "No PV available yet.".to_string());
            Some(pv_reply)
        } else {
            Some("I don't tell that to my opponent, sorry.".to_string())
        }
    } else {
        None
    };

    if let Some(msg) = reply {
        info!("*** {} [{room}] {}: {msg}", ctx.game_url, ctx.my_username);
        let api_clone = api.clone();
        let gid = ctx.game_id.to_string();
        let room_owned = room.to_string();
        tokio::spawn(async move {
            api_clone.send_chat(&gid, &room_owned, &msg).await;
        });
    }
}

fn truncate_chat(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out = String::new();
    for word in s.split_whitespace() {
        let next_len = if out.is_empty() {
            word.chars().count()
        } else {
            out.chars().count() + 1 + word.chars().count()
        };
        if next_len > max_chars.saturating_sub(3) {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_long_pv_cleanly() {
        let long = "PV: ".to_string() + &"e2e4 ".repeat(40);
        let short = truncate_chat(&long, 140);
        assert!(short.chars().count() <= 140);
        assert!(short.ends_with("..."));
    }
}
