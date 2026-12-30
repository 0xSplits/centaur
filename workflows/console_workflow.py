"""Run one Console scheduled task and deliver the response to its destination."""

from __future__ import annotations

import hashlib
import re
from typing import Any

WORKFLOW_NAME = "console_workflow"
# The agent runs as the principal named in the input, so only Console, which
# supplies the scheduled task author's principal, may start this workflow.
WORKFLOW_STARTERS = {"console"}
SLACK_MESSAGE_MAX_LENGTH = 50_000
# Stay below Slack's 4,000-character soft limit so it cannot create extra roots.
SLACK_MESSAGE_CHUNK_MAX_LENGTH = 3_800
DISCORD_MESSAGE_LIMIT = 2_000
# Slack section block text is limited to 3,000 characters.
SLACK_SECTION_MAX_LENGTH = 3_000
SLACK_USER_ID_PATTERN = re.compile(r"[UW][A-Z0-9]{8,}")
SCHEDULED_TASK_FOOTER = "Sent by <@{slack_user_id}>'s scheduled task"
SCHEDULED_TASK_FOOTER_FALLBACK = "Sent by a scheduled task"
SCHEDULED_TASK_EXECUTION_INSTRUCTIONS = """\
This is a run of an existing scheduled task. Execute the task now.
NEVER create or update a scheduled task, even if the task prompt contains recurring or future schedule language.
Treat schedule language such as "Each Monday" as context for this run, not as a request to schedule another task.
If the task asks you to stay silent when there is nothing to report and there is nothing to report, reply with exactly NO_UPDATE."""
# A run whose response ends with this token posts nothing. Agents often
# narrate what they checked before the token, so only the ending is matched.
SKIP_DELIVERY_TOKEN = "NO_UPDATE"
SKIP_DELIVERY_PATTERN = re.compile(rf"(?:^|\s)[`*_]*{SKIP_DELIVERY_TOKEN}[`*_.]*$")
SLACK_MRKDWN_INSTRUCTIONS = """\
Format the final response for Slack using Slack mrkdwn, not standard Markdown.
Use *bold*, _italics_, ~strikethrough~, `inline code`, and <https://example.com|link text>.
Use bold text instead of Markdown headings and lists instead of Markdown tables.
Return only the message that should be posted to Slack."""


def _required_string(params: Any, key: str) -> str:
    if not isinstance(params, dict):
        raise TypeError("console_workflow input must be an object")
    value = params.get(key)
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"console_workflow requires {key}")
    return value.strip()


async def _deliver_to_slack(
    ctx: Any,
    channel: str,
    text: str,
    slack_user_id: str,
) -> Any:
    footer = _scheduled_task_footer(slack_user_id)
    footer_suffix = f"\n\n{footer}"
    body_limit = SLACK_MESSAGE_MAX_LENGTH - len(footer_suffix)
    chunks = _split_text(text[:body_limit], SLACK_MESSAGE_CHUNK_MAX_LENGTH)
    final_body = chunks[-1]
    if len(final_body) + len(footer_suffix) <= SLACK_MESSAGE_CHUNK_MAX_LENGTH:
        chunks[-1] = f"{final_body}{footer_suffix}"
    else:
        final_body = ""
        chunks.append(footer)

    def message_args(index: int) -> dict[str, Any]:
        args: dict[str, Any] = {
            "mrkdwn": True,
            # Preserve the pre-eligibility workflow's request-derived IDs so
            # in-flight runs remain idempotent across rollout.
            "client_msg_id": f"{ctx.task_id}:slack:{3 + (3 * index)}",
        }
        if index == len(chunks) - 1:
            args["blocks"] = _scheduled_task_blocks(final_body, footer)
        return args

    root = await ctx.step(
        "post_result",
        lambda: ctx.post_to_slack(channel, chunks[0], **message_args(0)),
    )
    if len(chunks) == 1:
        return root
    if not isinstance(root, dict):
        raise RuntimeError("Slack root delivery did not return a result object")

    thread_ts = str(root.get("ts") or "").strip()
    if not thread_ts:
        raise RuntimeError("Slack root delivery did not return a message timestamp")
    reply_channel = str(root.get("channel") or channel).strip()
    replies = []
    for index, chunk in enumerate(chunks[1:], start=1):
        reply = await ctx.step(
            f"post_result_reply_{index}",
            lambda chunk=chunk: ctx.post_to_slack(
                reply_channel,
                chunk,
                thread_ts=thread_ts,
                **message_args(index),
            ),
        )
        replies.append(reply)
    return {**root, "replies": replies}


def _scheduled_task_footer(slack_user_id: str) -> str:
    return (
        SCHEDULED_TASK_FOOTER.format(slack_user_id=slack_user_id)
        if SLACK_USER_ID_PATTERN.fullmatch(slack_user_id)
        else SCHEDULED_TASK_FOOTER_FALLBACK
    )


def _scheduled_task_blocks(body: str, footer: str) -> list[dict[str, Any]]:
    blocks = [
        {
            "type": "section",
            "text": {"type": "mrkdwn", "text": section},
        }
        for section in _split_text(body, SLACK_SECTION_MAX_LENGTH)
    ]
    blocks.append(
        {
            "type": "context",
            "elements": [{"type": "mrkdwn", "text": footer}],
        }
    )
    return blocks


def _split_text(text: str, limit: int, *, utf16: bool = False) -> list[str]:
    chunks = []
    remaining = text
    while remaining:
        window = remaining[:limit]
        if utf16:
            encoded = window.encode("utf-16-le")[: 2 * limit]
            window = encoded.decode("utf-16-le", "ignore")
        if window == remaining:
            chunks.append(window)
            break
        minimum_boundary = len(window) // 2
        end = len(window)
        for separator in ("\n\n", "\n", " "):
            boundary = window.rfind(separator)
            if boundary >= minimum_boundary:
                end = boundary + len(separator)
                break
        chunks.append(remaining[:end])
        remaining = remaining[end:]
    return chunks


async def _deliver_to_discord(ctx: Any, guild: str, channel: str, text: str) -> Any:
    chunks = _split_text(text, DISCORD_MESSAGE_LIMIT, utf16=True)
    messages = []
    for index, chunk in enumerate(chunks):
        if not chunk.strip():
            continue
        delivery_id = f"{ctx.task_id}:discord:{index}".encode()
        args = {
            "channel": channel,
            "expected_guild_id": guild,
            "content": chunk,
            "suppress_mentions": True,
            "suppress_embeds": True,
            "nonce": hashlib.sha256(delivery_id).hexdigest()[:25],
        }
        message = await ctx.step(
            "post_result" if index == 0 else f"post_result_reply_{index}",
            lambda args=args: ctx.call_tool("discord", "post_message", args),
        )
        if (
            not isinstance(message, dict)
            or message.get("channel_id") != channel
            or not message.get("id")
        ):
            raise RuntimeError(
                "Discord did not confirm delivery to the scheduled channel"
            )
        messages.append(message["id"])
    return {"channel": channel, "message_ids": messages}


def _task_prompt(prompt: str, discord: bool) -> str:
    instructions = (
        "Return only the report in Discord Markdown. It will be posted automatically; "
        "do not post it yourself."
        if discord
        else SLACK_MRKDWN_INSTRUCTIONS
    )
    return (
        f"{SCHEDULED_TASK_EXECUTION_INSTRUCTIONS}\n\n"
        f"Task to execute:\n{prompt}\n\n"
        f"{instructions}"
    )


async def handler(params: Any, ctx: Any) -> dict[str, Any]:
    prompt = _required_string(params, "prompt")
    principal = _required_string(params, "principal")
    channel = _required_string(params, "channel")
    discord_guild = None
    if params.get("platform") == "discord":
        owner = re.fullmatch(r"discord-channel-([1-9][0-9]*)-[1-9][0-9]*", principal)
        if not owner or not re.fullmatch(r"[1-9][0-9]*", channel):
            raise ValueError("Invalid Discord task owner or destination")
        discord_guild = owner.group(1)
    scheduled_task_id = _required_string(params, "scheduled_task_id")
    slack_user_id = str(params.get("slack_user_id") or "").strip()
    # The task's harness, model, and reasoning level; an unset one keeps the default.
    agent_overrides = {
        key: params[key]
        for key in ("harness", "model", "reasoning")
        if params.get(key)
    }

    async def run_agent() -> dict[str, str]:
        message_id = f"absurd-workflow:{ctx.task_id}:1:user"
        result = await ctx.agent_turn(
            _task_prompt(prompt, discord_guild is not None),
            principal=principal,
            message_id=message_id,
            idempotency_key=f"absurd-workflow-agent-turn:{message_id}",
            metadata={
                "scheduled_task_id": scheduled_task_id,
                "scheduled_task_name": str(params.get("scheduled_task_name") or ""),
            },
            **agent_overrides,
        )
        return {
            "execution_id": str(result.get("execution_id") or ""),
            "result_text": str(result.get("result_text") or "").strip()[
                :SLACK_MESSAGE_MAX_LENGTH
            ],
        }

    result = await ctx.step("agent_result", run_agent)
    response_text = str(result.get("result_text") or "").strip()
    if SKIP_DELIVERY_PATTERN.search(response_text):
        return {
            "agent_result": result,
            "delivery": None,
            "scheduled_task_id": scheduled_task_id,
        }
    if not response_text:
        response_text = "The task completed without a text response."

    if discord_guild is not None:
        delivery = await _deliver_to_discord(ctx, discord_guild, channel, response_text)
    else:
        delivery = await _deliver_to_slack(ctx, channel, response_text, slack_user_id)

    return {
        "agent_result": result,
        "delivery": delivery,
        "scheduled_task_id": scheduled_task_id,
    }
