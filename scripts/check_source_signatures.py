#!/usr/bin/env python3
#
# chrono-protocol
# check_source_signatures.py
#
# Created by Kimiharu Miyakoshi on 2026/11/03.
# Copyright © 2003-2026 Chronosystem Co., Ltd.
# SPDX-License-Identifier: MIT
#

"""Check the signature header of source files.

The same file is placed in every repository; keep the copies identical.
"""
import argparse
import datetime
import re
import subprocess
import sys
from pathlib import PurePosixPath

SLASH_EXT = {'.swift'}
BLOCK_EXT = {'.kt', '.kts', '.java', '.ts', '.tsx', '.js', '.mjs', '.cjs', '.rs'}
HASH_EXT = {'.py', '.sh'}
# docs/ holds documents and evidence snapshots of sources, kept as captured.
SKIP_PARTS = {'docs', 'vendor', 'node_modules', 'fixtures', 'build', '.gradle', '.kotlin', 'DerivedData', '.build'}
SKIP_NAMES = {'Package.swift', 'next-env.d.ts', 'gradlew'}
# Pinned by scripts/ui_quality_harness.py SWIFTLINT_REUSE_CONTRACT.
SKIP_PATHS = {'scripts/verify-ios-swiftlint.sh', 'scripts/lib/ios-test-common.sh'}
# The author is whoever writes the file; only the shape of the name is checked.
CREATED = re.compile(r'Created by (\S(?:.*\S)?) on (\d{4}/\d{2}/\d{2})\.')
COPYRIGHT = 'Copyright © 2003-{year} Chronosystem Co., Ltd. All Rights Reserved.'
COPYRIGHT_RE = re.compile(r'Copyright © 2003-\d{4} Chronosystem Co\., Ltd\. All Rights Reserved\.')
# Open-source products (--license): no reservation of rights, and the SPDX line follows.
OPEN_COPYRIGHT = 'Copyright © 2003-{year} Chronosystem Co., Ltd.'
OPEN_COPYRIGHT_RE = re.compile(r'Copyright © 2003-\d{4} Chronosystem Co\., Ltd\.')
# A path must follow; Rust inner attributes (#![...]) are not shebangs.
SHEBANG = re.compile(r'#!\s*/')
AI_SIGNATURE = re.compile(r'Created by (?:GitHub Copilot|Copilot|Claude|ChatGPT|OpenAI|Codex|Gemini|AI\b)', re.I)


def kind(path, text):
    p = PurePosixPath(path)
    if SKIP_PARTS.intersection(p.parts[:-1]) or p.name in SKIP_NAMES or path in SKIP_PATHS:
        return None
    if p.suffix in SLASH_EXT:
        return 'slash'
    if p.suffix in BLOCK_EXT:
        return 'block'
    if p.suffix in HASH_EXT:
        return 'hash'
    if not p.suffix and re.match(r'#!\S*(/|env )(ba|z)?sh\b', text):
        return 'hash'
    return None


def expected(style, product, name, license=None):
    """The header lines; with a license, an SPDX line comes before the closing line."""
    if style == 'slash':
        lines = ['//', '//  ' + name, '//  ' + product, '//', '//  Created', '//  Copyright', '//']
    elif style == 'block':
        lines = ['/*', ' * ' + product, ' * ' + name, ' *', ' * Created', ' * Copyright', ' */']
    else:
        lines = ['#', '# ' + product, '# ' + name, '#', '# Created', '# Copyright', '#']
    if license:
        lines.insert(6, lines[5][:-len('Copyright')] + 'SPDX-License-Identifier: ' + license)
    return lines


def check_text(path, text, product, today, license=None):
    style = kind(path, text)
    if style is None:
        return []
    lines = text.splitlines()
    errors = []
    if AI_SIGNATURE.search('\n'.join(lines[:15])):
        errors.append('AI 名義の署名は書かない')
    start = 1 if lines and SHEBANG.match(lines[0]) else 0
    if any(SHEBANG.match(line) for line in lines[1:10]):
        errors.append('shebang（#!）は 1 行目に置く')
    want = expected(style, product, PurePosixPath(path).name, license)
    size = len(want)
    head = lines[start:start + size]
    if len(head) < size:
        return errors + [f'署名がない（先頭 {size} 行の形にならない）']
    labels = ('形', 'ファイル名', '製品名', '形') if style == 'slash' else ('形', '製品名', 'ファイル名', '形')
    for index, label in enumerate(labels):
        if head[index] != want[index]:
            errors.append(f'{start + index + 1} 行目（{label}）: {want[index]!r} であるべき（今は {head[index]!r}）')
    prefix = want[4][:-len('Created')]
    created = CREATED.fullmatch(head[4][len(prefix):]) if head[4].startswith(prefix) else None
    if not created:
        errors.append(f'{start + 5} 行目: {prefix}Created by <名前> on yyyy/MM/dd. であるべき')
    else:
        try:
            date = datetime.datetime.strptime(created.group(2), '%Y/%m/%d').date()
            if date > today:
                errors.append(f'{start + 5} 行目: 日付が今日より後')
        except ValueError:
            errors.append(f'{start + 5} 行目: 実在しない日付')
    copyright_re, copyright_text = (OPEN_COPYRIGHT_RE, OPEN_COPYRIGHT) if license else (COPYRIGHT_RE, COPYRIGHT)
    if not (head[5].startswith(prefix) and copyright_re.fullmatch(head[5][len(prefix):])):
        errors.append(f'{start + 6} 行目: {prefix}{copyright_text.format(year=today.year)} であるべき')
    if license and head[6] != want[6]:
        errors.append(f'{start + 7} 行目（SPDX）: {want[6]!r} であるべき（今は {head[6]!r}）')
    closing = (want[-1],) + ((' *',) if style == 'block' else ())
    if head[-1] not in closing:
        errors.append(f'{start + size} 行目（形）: {want[-1]!r} であるべき（今は {head[-1]!r}）')
    return errors


def git(*args, cwd=None):
    return subprocess.run(['git', '-c', 'core.quotePath=false', *args], cwd=cwd, check=True,
                          capture_output=True, text=True).stdout


def targets(mode, paths):
    if mode == 'staged':
        names = git('diff', '--cached', '--name-only', '--diff-filter=ACMR').splitlines()
        return [(n, lambda n=n: git('show', ':' + n)) for n in names]
    names = paths or git('ls-files').splitlines()
    return [(n, lambda n=n: open(n, encoding='utf-8', errors='replace').read()) for n in names]


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    group = parser.add_mutually_exclusive_group()
    group.add_argument('--staged', action='store_true', help='check staged contents (pre-commit)')
    group.add_argument('--all', action='store_true', help='check all tracked files')
    parser.add_argument('--product', default='SafeTap')
    parser.add_argument('--license', help='SPDX id of an open-source product: no "All Rights Reserved", SPDX line required')
    parser.add_argument('paths', nargs='*')
    args = parser.parse_args(argv)
    today = datetime.date.today()
    failures = 0
    checked = 0
    for name, read in targets('staged' if args.staged else 'files', [] if args.all else args.paths):
        if kind(name, '') is None and PurePosixPath(name).suffix:
            continue
        try:
            text = read()
        except (OSError, subprocess.CalledProcessError):
            continue
        if kind(name, text) is None:
            continue
        checked += 1
        for error in check_text(name, text, args.product, today, args.license):
            failures += 1
            print(f'{name}: {error}')
    if failures:
        print(f'[signature] NG: {failures} 件。形式は scripts/check_source_signatures.py の expected() を参照', file=sys.stderr)
        return 1
    print(f'[signature] OK: {checked} file(s) checked')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
