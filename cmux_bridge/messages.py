"""All user-facing copy for the phone side (Feishu / WeChat). One place, so the
experience reads like one voice.

Rules for every string here (see UX_REVIEW.md):
  1. name the session it is about: 「chat」
  2. say what happened; on failure add the one next step
  3. no internal words: no acp / cmux-bridge / surface / transcript / socket / session id / Esc
  4. short: one message, no tables, no "请稍后重试" without saying what to do
  5. never claim success or completion that did not happen
"""

from __future__ import annotations

from .discovery import state_label


def _q(name: str) -> str:
    return f"「{name}」" if name else "会话"


def _fmt_duration(seconds: float) -> str:
    s = float(seconds)
    if s >= 60.0 and abs(s % 60.0) < 1e-9:
        return f"{int(s // 60)} 分钟"
    if s >= 60.0:
        m = f"{s / 60.0:.1f}".rstrip("0").rstrip(".")
        return f"{m} 分钟"
    return f"{s:g} 秒"


def reply_tag(name: str, state: str = "") -> str:
    """One-line session identity appended to a reply when the session changed."""
    if state:
        return f"— {_q(name)} · {state_label(state)}"
    return f"— {_q(name)}"


# ---- first contact / not bound to a session --------------------------------

def onboarding(sessions: list[tuple[str, str]] | None, error: str = "") -> str:
    """sessions: [(name, state), ...] in the same order as /list (1-based)."""
    if error:
        return (
            "👋 还没有选择会话，也读不到 cmux 的会话列表（cmux 可能没在运行）。\n"
            "在 Mac 上确认 cmux 开着，然后发 /list 或 /new。"
        )
    if not sessions:
        return (
            "👋 还没有选择会话，cmux 里现在也没有正在运行的 Claude Code 会话。\n"
            "发 /new 新起一个，或者在 Mac 的 cmux 里打开会话后发 /list。"
        )
    lines = [
        "👋 还没有选择会话。发 /new 可以新起一个 Claude Code 会话，也可以从下面已有的里面选：",
        "",
        "现在可以接管：",
    ]
    for i, (name, state) in enumerate(sessions, 1):
        lines.append(f"{i}. {name} — {state_label(state)}")
    lines += ["", "发 /switch 1 选中第 1 个，然后直接发消息就行；也可以发 /list 后点一下要接管的会话。/read 看最近回复。"]
    return "\n".join(lines)


def no_session_picked() -> str:
    return "这条消息没有对应的会话。发 /list 后点一下要接管的会话。"


# ---- submit failures (acp_server prefixes "⚠️ ") -----------------------------

def empty() -> str:
    return "消息是空的，没有发送。"


def busy_lock(name: str) -> str:
    return f"{_q(name)}上一条还在发送中，这条没发。等它回完再发。"


def busy_running(name: str) -> str:
    return f"{_q(name)}正在处理上一轮，还没结束，这条没发。等它回完，或者发 /stop 中断它。"


def cmux_timeout() -> str:
    return "没法确认消息有没有送达（后台没响应）。发 /list 看一眼状态，再决定要不要重发。"


def cmux_down() -> str:
    return "连不上 cmux（它可能没在运行），没发送。在 Mac 上确认 cmux 开着后再试。"


def session_gone(name: str) -> str:
    return f"{_q(name)}已经不在 cmux 里了（可能退出了），没发送。发 /list 重新选一个。"


def state_unknown(name: str) -> str:
    return f"{_q(name)}现在的界面不是 Claude 的输入框（可能还在忙，或弹了别的东西），为了安全没发。发 /list 看一眼它的状态。"


def dialog_open(name: str) -> str:
    return f"{_q(name)}正弹着一个确认框，等你在 Mac 上处理，这条没发。处理完再发就行。"


def draft_present(name: str) -> str:
    return f"{_q(name)}的输入框里还有没发出去的草稿（在 Mac 上打的），为了不盖掉它，这条没发。草稿处理掉以后再发。"


def duplicate(window: float = 30.0) -> str:
    return f"这条和刚发出去的内容一样，已经跳过（{_fmt_duration(window)}内不重复发）。刚才如果没看到回复，发 /read 看进展。"


def cmd_failed(detail: str) -> str:
    return f"cmux 没有执行这次操作：{detail}"


def no_ack(name: str, ack_timeout: float = 15.0) -> str:
    return f"已经打进{_q(name)}的输入框，但 {_fmt_duration(ack_timeout)}内没看到它开始处理，可能没送进对话。发 /read 看看有没有到。"


def timeout(name: str, turn_timeout: float = 1800.0) -> str:
    return f"等了 {_fmt_duration(turn_timeout)}还没有回复，{_q(name)}可能还在跑。发 /read 看进展，或者 /stop 中断。"


def cancelled(name: str) -> str:
    return f"⏹ 已让{_q(name)}中断。它停在哪一步不知道，发 /read 看最近记录。"


def no_text(name: str) -> str:
    return f"{_q(name)}结束了这一轮，但没有文字回复。发 /read 看看发生了什么。"


def session_ended(name: str) -> str:
    return f"{_q(name)}在回复过程中退出了，这一轮没有结果。发 /list 重新选一个。"


def internal(detail: str) -> str:
    return f"内部出错：{detail}。发 /list 重试。"


def dialog_during_turn(name: str) -> str:
    return f"{_q(name)}弹出了确认框，正在等你在 Mac 上点。点完再发消息就行，这一轮先不算完成。"


# ---- /read ----------------------------------------------------------------

def read_header(name: str, n: int, state: str = "") -> str:
    if state:
        return f"📋 {_q(name)} · {state_label(state)} · 最近 {n} 条："
    return f"📋 {_q(name)}最近 {n} 条："


def read_empty(name: str, state: str = "") -> str:
    if state:
        return f"{_q(name)} · {state_label(state)} · 还没有可显示的对话记录。"
    return f"{_q(name)}还没有可显示的对话记录。"


def read_no_path(name: str) -> str:
    return f"{_q(name)}没有可读的对话记录。"


def read_more_hint() -> str:
    return "发 /read 20 可以看更早的内容。"


# ---- ACP-level rejections ---------------------------------------------------

def not_text() -> str:
    return "现在只支持文字，图片和文件还没做。"


def list_unavailable(detail: str) -> str:
    return f"读不到会话列表：{detail[:160]}"


def new_session_failed() -> str:
    return "⚠️ 新会话没有起来。在 Mac 上确认 cmux 开着，并看一眼新开的窗口有没有停在确认框；处理好后发 /new 再试。"
