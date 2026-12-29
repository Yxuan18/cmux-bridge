//! All user-facing copy for the phone side (Feishu / WeChat). One place, so the
//! experience reads like one voice.
//!
//! Rules for every string here (see UX_REVIEW.md):
//!   1. name the session it is about: 「chat」
//!   2. say what happened; on failure add the one next step
//!   3. no internal words: no acp / cmux-bridge / surface / transcript / socket / session id / Esc
//!   4. short: one message, no tables, no "请稍后重试" without saying what to do
//!   5. never claim success or completion that did not happen

use crate::discovery::state_label;

fn q(name: &str) -> String {
    if name.is_empty() {
        "会话".to_string()
    } else {
        format!("「{}」", name)
    }
}

fn fmt_duration(seconds: f64) -> String {
    let s = if seconds.is_finite() {
        seconds.max(0.0)
    } else {
        0.0
    };
    if s >= 60.0 && (s % 60.0).abs() < 1e-9 {
        format!("{} 分钟", (s / 60.0) as i64)
    } else if s >= 60.0 {
        let m = format!("{:.1}", s / 60.0);
        let m = m.trim_end_matches('0').trim_end_matches('.');
        format!("{} 分钟", m)
    } else {
        format!("{} 秒", s)
    }
}

pub fn reply_tag(name: &str, state: &str) -> String {
    if state.is_empty() {
        format!("— {}", q(name))
    } else {
        format!("— {} · {}", q(name), state_label(state))
    }
}

// ---- first contact / not bound to a session --------------------------------

/// sessions: [(name, state), ...] in the same order as /list (1-based).
pub fn onboarding(sessions: Option<&[(String, String)]>, error: &str) -> String {
    if !error.is_empty() {
        return "👋 还没有选择会话，也读不到 cmux 的会话列表（cmux 可能没在运行）。\n在 Mac 上确认 cmux 开着，然后发 /list 或 /new。".to_string();
    }
    let sessions = match sessions {
        Some(s) if !s.is_empty() => s,
        _ => {
            return "👋 还没有选择会话，cmux 里现在也没有正在运行的 Claude Code 会话。\n发 /new 新起一个，或者在 Mac 的 cmux 里打开会话后发 /list。".to_string();
        }
    };
    let mut lines: Vec<String> = vec![
        "👋 还没有选择会话。发 /new 可以新起一个 Claude Code 会话，也可以从下面已有的里面选："
            .to_string(),
        String::new(),
        "现在可以接管：".to_string(),
    ];
    for (i, (name, state)) in sessions.iter().enumerate() {
        lines.push(format!("{}. {} — {}", i + 1, name, state_label(state)));
    }
    lines.push(String::new());
    lines.push("发 /switch 1 选中第 1 个，然后直接发消息就行；也可以发 /list 后点一下要接管的会话。/read 看最近回复。".to_string());
    lines.push("如果 /switch 找不到某个会话（cc-connect 1.5.8+ 只显示它跟踪过的），发 /cmux list 看全部，再用 /cmux claim <短号> 接管。".to_string());
    lines.join("\n")
}

#[allow(dead_code)]
pub fn no_session_picked() -> String {
    "这条消息没有对应的会话。发 /list 后点一下要接管的会话。".to_string()
}

// ---- submit failures (acp_server prefixes "⚠️ ") -----------------------------

pub fn empty() -> String {
    "消息是空的，没有发送。".to_string()
}

pub fn busy_lock(name: &str) -> String {
    format!("{}上一条还在发送中，这条没发。等它回完再发。", q(name))
}

pub fn busy_running(name: &str) -> String {
    format!(
        "{}正在处理上一轮，还没结束，这条没发。等它回完，或者发 /stop 中断它。",
        q(name)
    )
}

pub fn cmux_timeout() -> String {
    "没法确认消息有没有送达（后台没响应）。发 /list 看一眼状态，再决定要不要重发。".to_string()
}

pub fn cmux_down() -> String {
    "连不上 cmux（它可能没在运行），没发送。在 Mac 上确认 cmux 开着后再试。".to_string()
}

pub fn session_gone(name: &str) -> String {
    format!(
        "{}已经不在 cmux 里了（可能退出了），没发送。发 /list 重新选一个。",
        q(name)
    )
}

pub fn state_unknown(name: &str) -> String {
    format!("{}现在的界面不是 Claude 的输入框（可能还在忙，或弹了别的东西），为了安全没发。发 /list 看一眼它的状态。", q(name))
}

pub fn dialog_open(name: &str) -> String {
    format!(
        "{}正弹着一个确认框，等你在 Mac 上处理，这条没发。处理完再发就行。",
        q(name)
    )
}

pub fn draft_present(name: &str) -> String {
    format!("{}的输入框里还有没发出去的草稿（在 Mac 上打的），为了不盖掉它，这条没发。草稿处理掉以后再发。", q(name))
}

pub fn duplicate(window: f64) -> String {
    format!(
        "这条和刚发出去的内容一样，已经跳过（{}内不重复发）。刚才如果没看到回复，发 /read 看进展。",
        fmt_duration(window)
    )
}

pub fn cmd_failed(detail: &str) -> String {
    format!("cmux 没有执行这次操作：{}", detail)
}

pub fn no_ack(name: &str, ack_timeout: f64) -> String {
    format!(
        "已经打进{}的输入框，但 {}内没看到它开始处理，可能没送进对话。发 /read 看看有没有到。",
        q(name),
        fmt_duration(ack_timeout)
    )
}

pub fn timeout(name: &str, turn_timeout: f64) -> String {
    format!(
        "等了 {}还没有回复，{}可能还在跑。发 /read 看进展，或者 /stop 中断。",
        fmt_duration(turn_timeout),
        q(name)
    )
}

pub fn cancelled(name: &str) -> String {
    format!(
        "⏹ 已让{}中断。它停在哪一步不知道，发 /read 看最近记录。",
        q(name)
    )
}

pub fn no_text(name: &str) -> String {
    format!(
        "{}结束了这一轮，但没有文字回复。发 /read 看看发生了什么。",
        q(name)
    )
}

pub fn session_ended(name: &str) -> String {
    format!(
        "{}在回复过程中退出了，这一轮没有结果。发 /list 重新选一个。",
        q(name)
    )
}

pub fn internal(detail: &str) -> String {
    format!("内部出错：{}。发 /list 重试。", detail)
}

pub fn dialog_during_turn(name: &str) -> String {
    format!(
        "{}弹出了确认框，正在等你在 Mac 上点。点完再发消息就行，这一轮先不算完成。",
        q(name)
    )
}

// ---- /cmux (list / claim untracked sessions for cc-connect 1.5.8+) ---------

pub fn cmux_usage() -> String {
    "用法：/cmux list 看全部会话；/cmux claim <短号> 选定要接管的会话；/cmux cancel 取消待接管的选择。".to_string()
}

pub fn cmux_list_empty() -> String {
    "cmux 里现在没有正在运行的 Claude Code 会话。".to_string()
}

pub fn cmux_list_header(n: usize) -> String {
    format!("cmux 里现在有 {} 个 Claude Code 会话：", n)
}

pub fn cmux_list_line(i: usize, name: &str, state: &str, code: &str, tag: &str) -> String {
    format!(
        "{}. {} — {} · {} · {}",
        i,
        name,
        state_label(state),
        code,
        tag
    )
}

pub fn cmux_list_hint() -> String {
    "发 /cmux claim <短号> 选择要接管的会话，例如 /cmux claim 3f2a1b9c；已跟踪的直接用 /list 或 /switch。".to_string()
}

pub fn cmux_claim_usage() -> String {
    "要接管哪个会话？先发 /cmux list 看短号，再发 /cmux claim <短号>。".to_string()
}

pub fn cmux_claim_bad_selector() -> String {
    "短号要至少 6 位十六进制字符；先发 /cmux list 看短号。".to_string()
}

pub fn cmux_claim_not_found() -> String {
    "没有找到这个短号对应的会话，可能已经退出了。发 /cmux list 重新看。".to_string()
}

pub fn cmux_claim_ambiguous() -> String {
    "这个短号对应不止一个会话，请多写几位；发 /cmux list 看完整短号。".to_string()
}

pub fn cmux_claim_not_idle(name: &str, state: &str) -> String {
    format!(
        "{}现在不是「💤 等待输入」（{}），等它空闲后再接管。",
        q(name),
        state_label(state)
    )
}

pub fn cmux_claim_tracked(name: &str) -> String {
    format!(
        "{}已经在 cc-connect 的会话列表里了，直接用 /list 或 /switch 选它，不用接管。",
        q(name)
    )
}

pub fn cmux_claim_store_unreadable() -> String {
    "读不到 cc-connect 的会话记录，暂时无法确认归属，没接管；确认权限后再试 /cmux claim。"
        .to_string()
}

pub fn cmux_list_store_warn() -> String {
    "（读不到 cc-connect 的会话记录，暂时分不清已跟踪/可接管；接管前会再确认归属。）".to_string()
}

pub fn cmux_claim_save_failed() -> String {
    "没保存待接管的选择，没接管。再试一次 /cmux claim。".to_string()
}

pub fn cmux_claim_cancel_failed() -> String {
    "没能取消待接管的选择，再试一次 /cmux cancel。".to_string()
}

pub fn cmux_claim_ready(name: &str, code: &str, ttl: f64) -> String {
    format!(
        "已选定{}（{}）。现在发 /new 开始新对话，然后发第一条消息，就会接管它（{}内有效）。",
        q(name),
        code,
        fmt_duration(ttl)
    )
}

pub fn cmux_cancel_done(had: bool) -> String {
    if had {
        "已取消待接管的会话选择。".to_string()
    } else {
        "现在没有待接管的会话选择。".to_string()
    }
}

// Failure messages kept by session/new when a pending claim could not be used.
pub fn cmux_claim_bad_record() -> String {
    "待接管的记录无效或已损坏，请重新 /cmux claim。".to_string()
}

pub fn cmux_claim_store_failed_no_new() -> String {
    "读不到 cc-connect 的会话记录，暂时无法确认归属，没接管，也没有新开会话。确认权限后再试。"
        .to_string()
}

pub fn cmux_claim_lookup_failed(detail: &str) -> String {
    format!(
        "暂时读不到 cmux 的会话状态，没接管，也没有新开会话（{}）。稍后再发 /cmux list 看看。",
        detail
    )
}

pub fn cmux_claim_gone_no_new(name: &str) -> String {
    format!(
        "要接管的{}已经不在了，没有新开会话。发 /cmux list 重新选。",
        q(name)
    )
}

pub fn cmux_claim_not_idle_no_new(name: &str, state: &str) -> String {
    format!(
        "要接管的{}现在不是「💤 等待输入」（{}），没接管，也没有新开会话。等它空闲后再发 /cmux claim。",
        q(name),
        state_label(state)
    )
}

pub fn cmux_claim_tracked_no_new(name: &str) -> String {
    format!(
        "{}已经被 cc-connect 接管了，去 /list 选它；这次没有新开会话。",
        q(name)
    )
}

// ---- /read ----------------------------------------------------------------

pub fn read_header(name: &str, n: usize, state: &str) -> String {
    if state.is_empty() {
        format!("📋 {}最近 {} 条：", q(name), n)
    } else {
        format!("📋 {} · {} · 最近 {} 条：", q(name), state_label(state), n)
    }
}

pub fn read_empty(name: &str, state: &str) -> String {
    if state.is_empty() {
        format!("{}还没有可显示的对话记录。", q(name))
    } else {
        format!(
            "{} · {} · 还没有可显示的对话记录。",
            q(name),
            state_label(state)
        )
    }
}

pub fn read_no_path(name: &str) -> String {
    format!("{}没有可读的对话记录。", q(name))
}

pub fn read_more_hint() -> String {
    "发 /read 20 可以看更早的内容。".to_string()
}

// ---- ACP-level rejections ---------------------------------------------------

pub fn not_text() -> String {
    "现在只支持文字，图片和文件还没做。".to_string()
}

pub fn list_unavailable(detail: &str) -> String {
    format!(
        "读不到会话列表：{}",
        crate::util::truncate_chars(detail, 160)
    )
}

pub fn new_session_failed() -> String {
    "⚠️ 新会话没有起来。在 Mac 上确认 cmux 开着，并看一眼新开的窗口有没有停在确认框；处理好后发 /new 再试。".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const JARGON: &[&str] = &[
        "acp",
        "cmux-bridge",
        "surface",
        "transcript",
        "socket",
        "Esc",
        "SessionEnd",
        "session id",
        "unbound",
    ];

    #[test]
    fn onboarding_lists_sessions_with_numbers_matching_list_order() {
        let sessions = vec![
            ("chat".to_string(), "等待输入".to_string()),
            ("tstools".to_string(), "正在运行".to_string()),
        ];
        let t = onboarding(Some(&sessions), "");
        assert!(t.contains("1. chat — 💤 等待输入"));
        assert!(t.contains("2. tstools — ⏳ 正在运行"));
        assert!(t.contains("/switch 1"));
        assert!(t.contains("/list"));
    }

    #[test]
    fn onboarding_no_sessions_points_to_list() {
        let t = onboarding(Some(&[]), "");
        assert!(t.contains("/list"));
        assert!(!t.contains("/switch"));
    }

    #[test]
    fn onboarding_list_error_says_cmux_may_be_down() {
        let t = onboarding(None, "boom");
        assert!(t.contains("/list"));
        assert!(t.contains("cmux"));
    }

    #[test]
    fn failures_name_session_and_next_step() {
        let cases: Vec<(&str, String)> = vec![
            ("busy_lock", busy_lock("chat")),
            ("busy_running", busy_running("chat")),
            ("session_gone", session_gone("chat")),
            ("state_unknown", state_unknown("chat")),
            ("dialog_open", dialog_open("chat")),
            ("draft_present", draft_present("chat")),
            ("no_ack", no_ack("chat", 15.0)),
            ("timeout", timeout("chat", 1800.0)),
            ("cancelled", cancelled("chat")),
            ("no_text", no_text("chat")),
            ("session_ended", session_ended("chat")),
            ("dialog_during_turn", dialog_during_turn("chat")),
        ];
        for (name, t) in cases {
            assert!(
                t.contains("「chat」"),
                "{} missing session name: {}",
                name,
                t
            );
            assert!(
                t.contains('/') || t.contains('再'),
                "{} should point at a next step: {}",
                name,
                t
            );
        }
    }

    #[test]
    fn state_header_and_durations_follow_inputs() {
        assert_eq!(
            read_header("chat", 5, "等待输入"),
            "📋 「chat」 · 💤 等待输入 · 最近 5 条："
        );
        assert_eq!(read_header("chat", 5, ""), "📋 「chat」最近 5 条：");
        assert_eq!(reply_tag("chat", "等待输入"), "— 「chat」 · 💤 等待输入");
        assert_eq!(reply_tag("chat", ""), "— 「chat」");
        assert!(duplicate(30.0).contains("30 秒内"));
        assert!(no_ack("chat", 15.0).contains("15 秒内"));
        assert!(timeout("chat", 1800.0).contains("等了 30 分钟"));
        assert!(timeout("chat", 120.0).contains("等了 2 分钟还没有回复"));
        assert!(timeout("chat", 90.0).contains("1.5 分钟"));
    }

    #[test]
    fn copy_carries_no_jargon() {
        let sessions = vec![("chat".to_string(), "等待输入".to_string())];
        let blobs = vec![
            onboarding(Some(&sessions), ""),
            onboarding(Some(&[]), ""),
            onboarding(None, "x"),
            empty(),
            busy_lock("chat"),
            busy_running("chat"),
            cmux_timeout(),
            cmux_down(),
            session_gone("chat"),
            state_unknown("chat"),
            dialog_open("chat"),
            draft_present("chat"),
            duplicate(30.0),
            cmd_failed("x"),
            no_ack("chat", 15.0),
            timeout("chat", 1800.0),
            cancelled("chat"),
            no_text("chat"),
            session_ended("chat"),
            internal("x"),
            dialog_during_turn("chat"),
            read_header("chat", 3, "等待输入"),
            read_empty("chat", "等待输入"),
            read_no_path("chat"),
            read_more_hint(),
            not_text(),
            list_unavailable("x"),
            new_session_failed(),
            reply_tag("chat", "等待输入"),
            cmux_usage(),
            cmux_list_empty(),
            cmux_list_header(2),
            cmux_list_line(1, "chat", "等待输入", "3f2a1b9c", "可接管"),
            cmux_list_hint(),
            cmux_claim_usage(),
            cmux_claim_bad_selector(),
            cmux_claim_not_found(),
            cmux_claim_ambiguous(),
            cmux_claim_not_idle("chat", "正在运行"),
            cmux_claim_tracked("chat"),
            cmux_claim_store_unreadable(),
            cmux_list_store_warn(),
            cmux_claim_save_failed(),
            cmux_claim_cancel_failed(),
            cmux_claim_lookup_failed("x"),
            cmux_claim_ready("chat", "3f2a1b9c", 300.0),
            cmux_cancel_done(true),
            cmux_claim_bad_record(),
            cmux_claim_store_failed_no_new(),
            cmux_claim_gone_no_new("chat"),
            cmux_claim_not_idle_no_new("chat", "正在运行"),
            cmux_claim_tracked_no_new("chat"),
        ];
        for b in blobs {
            let lower = b.to_lowercase();
            for word in JARGON {
                assert!(
                    !lower.contains(&word.to_lowercase()),
                    "{:?} in {:?}",
                    word,
                    b
                );
            }
        }
    }
}
