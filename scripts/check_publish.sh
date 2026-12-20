#!/usr/bin/env bash
#
# seseragi
# check_publish.sh
#
# Created by Kimiharu Miyakoshi on 2026/12/20.
# Copyright © 2003-2026 Chronosystem Co., Ltd.
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# What must not reach the public repository: secrets, private paths, AI attribution in commit
# messages and words listed in a private file. The tree is scanned whole; the history only from
# origin/main, which is already public.
#
#   scripts/check_publish.sh
#
# The private words live outside the repository, so the list itself is never published:
# ${XDG_CONFIG_HOME:-~/.config}/chrono-oss/internal-words.txt, one case-insensitive extended
# regular expression per line, # for comments. Without the file that check is skipped.
#
# The same file is shared by the Chronosystem open-source repositories; only this header differs.
# Allow test values in .gitleaks.toml at the root; without it the default rules apply.
set -euo pipefail

cd "$(dirname "$0")/.."

fail=0
bad() { printf 'NG  %s\n' "$*"; fail=1; }
ok() { printf 'ok  %s\n' "$*"; }

if git rev-parse --verify -q origin/main >/dev/null; then
    range="origin/main..HEAD"
else
    range="HEAD"
fi

if ! command -v gitleaks >/dev/null; then
    bad "gitleaks is not installed (brew install gitleaks)"
else
    # Only what git tracks (the index): ignored files such as keys.toml and target/ stay out.
    snap=$(mktemp -d)
    trap 'rm -rf "$snap"' EXIT
    git checkout-index -a --prefix="$snap/"
    conf=()
    [ -f .gitleaks.toml ] && conf=(-c .gitleaks.toml)
    if gitleaks dir "$snap" ${conf[@]+"${conf[@]}"} --no-banner --redact -l warn >/dev/null 2>&1 \
        && gitleaks git . --no-banner --redact -l warn --log-opts="$range" >/dev/null 2>&1; then
        ok "gitleaks: tree and $range"
    else
        bad "gitleaks found secrets; rerun its two commands in this script with -v to see them"
    fi
fi

# A home directory in a path names a person and a machine.
if hits=$(git grep -nIE '/(Users|home)/[a-z][a-z0-9._-]+/' -- . ':!scripts/check_publish.sh'); then
    bad "private paths:"
    printf '%s\n' "$hits" | head -20
else
    ok "no home directory paths"
fi

# Names and the attribution phrase stay on separate lines: chrono-protocol refuses a line with both.
names='claude|copilot|chatgpt|openai|codex|gemini|anthropic'
ai="co-authored-by:.*(${names})|generated (with|by) .*(${names})"
if [ "$range" != "HEAD" ] && msgs=$(git log --format='%h %B' "$range" | grep -iE "$ai"); then
    bad "AI attribution in commit messages:"
    printf '%s\n' "$msgs" | head -20
else
    ok "no AI attribution in commit messages of $range"
fi

words="${XDG_CONFIG_HOME:-$HOME/.config}/chrono-oss/internal-words.txt"
if [ ! -f "$words" ]; then
    ok "private words: skipped ($words not found)"
else
    patterns=$(grep -vE '^[[:space:]]*(#|$)' "$words" || true)
    if [ -z "$patterns" ]; then
        ok "private words: the list is empty"
    else
        tree=$(git grep -nIiE -f <(printf '%s\n' "$patterns") -- . || true)
        hist=""
        if [ "$range" != "HEAD" ]; then
            hist=$(git log -p --format='commit %h %s' "$range" \
                | grep -iE -f <(printf '%s\n' "$patterns") || true)
        fi
        if [ -n "$tree$hist" ]; then
            bad "private words (list: $words):"
            printf '%s\n' "$tree" "$hist" | grep -v '^$' | head -20
        else
            ok "no private words in the tree and $range"
        fi
    fi
fi

# Merged branches left on the remote clutter the public repository; reported, not failed.
stale=$(git branch -r --merged origin/main 2>/dev/null \
    | grep -vE 'origin/(HEAD|main)$|->' | sed 's/^ *//' || true)
if [ -n "$stale" ]; then
    printf 'note merged branches still on the remote (delete after the pull request):\n%s\n' "$stale"
fi

exit "$fail"
