#!/bin/sh
set -eu
root=${0%/*}

arg() {
    wanted=$1
    shift
    while [ "$#" -gt 1 ]; do
        if [ "$1" = "$wanted" ]; then
            printf '%s' "$2"
            return
        fi
        shift
    done
    return 1
}

case "${1:-}/${2:-}" in
    whoami/--as) key=whoami ;;
    auth/status) key=auth ;;
    im/+chat-list) key=chats ;;
    im/+chat-messages-list) key="messages-$(arg --chat-id "$@")" ;;
    im/+messages-reply) key=reply ;;
    im/+messages-resources-download) key="download-$(arg --file-key "$@")" ;;
    docs/+fetch) key=doc ;;
    *) exit 99 ;;
esac
printf '%s\n' "$key" >> "$root/calls"
printf '%s\n' "$@" > "$root/$key.args"
if [ -f "$root/$key.hold" ]; then
    : > "$root/$key.waiting"
    while [ -f "$root/$key.hold" ]; do /bin/sleep 0.01; done
fi
if [ -f "$root/$key.delay" ]; then
    printf '%s\n' "$$" > "$root/$key.pid"
    exec /bin/sleep "$(cat "$root/$key.delay")"
fi
if [ -f "$root/$key.exit" ]; then
    if [ -f "$root/$key.stderr" ]; then cat "$root/$key.stderr" >&2; fi
    if [ -f "$root/$key.json" ]; then cat "$root/$key.json"; fi
    exit "$(cat "$root/$key.exit")"
fi

case "$key" in
    whoami) fallback='{"profile":"default","identity":"user","available":true,"onBehalfOf":{"openId":"ou_owner","userName":"主机用户"}}' ;;
    auth) fallback='{"data":{"user":{"open_id":"ou_owner","name":"登录用户"}}}' ;;
    chats) fallback='{"ok":true,"data":{"chats":[]}}' ;;
    messages-*) fallback='{"ok":true,"data":{"messages":[],"has_more":false}}' ;;
    reply) fallback='{"ok":true,"data":{"message_id":"om_sent"}}' ;;
    doc) fallback='{"ok":true,"data":{"document":{"content":"# 项目说明\n版本 2 已上线。"}}}' ;;
    download-*)
        output=$(arg --output "$@")
        case "$output" in
            /*|*../*) exit 98 ;;
        esac
        if [ -f "$root/$key.bytes" ]; then
            cp "$root/$key.bytes" "$output"
        else
            printf '\211PNG\r\n\032\n' > "$output"
        fi
        fallback='{"ok":true,"data":{"size_bytes":8}}'
        ;;
esac
if [ -f "$root/$key.json" ]; then
    cat "$root/$key.json"
else
    printf '%s\n' "$fallback"
fi
