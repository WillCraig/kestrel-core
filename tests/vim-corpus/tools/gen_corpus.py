#!/usr/bin/env python3
"""Generate corpus.json for the Kestrel Vim conformance corpus.

Authoring-time only (not built by cargo). Run from the repo root or this
directory:  python3 tests/vim-corpus/tools/gen_corpus.py

Every case encodes intended Vim/plugin behaviour derived from the Vim
documentation and Will's IdeaVim config semantics (see ../README.md for
assumptions and known-uncertain points). No Vim/plugin source is used.

Case schema (all offsets are char offsets; *_lc is [line, char-col]):
  id, category, needs ("22"|"51"|"52"|"21"|"98"|null), live_mode (bool),
  buffer, cursor, cursor_lc, mode, sel_anchor (optional),
  keys (tokens), expect_buffer, expect_cursor, expect_cursor_lc,
  expect_mode, expect_sel_anchor (optional), registers (optional),
  notes (optional)
"""

import json
import os
import sys

CASES = []


def lines_of(t):
    res, s = [], 0
    for i, c in enumerate(t):
        if c == "\n":
            res.append((s, i))
            s = i + 1
    res.append((s, len(t)))
    return res


def line_bounds(t, pos):
    pos = max(0, min(pos, len(t)))
    for li, (s, e) in enumerate(lines_of(t)):
        if s <= pos <= e or (li == len(lines_of(t)) - 1 and pos == len(t)):
            # pos == e is the index of the '\n' (or len); it belongs to this line
            if pos == e and e < len(t) and t[e] == "\n" and pos != s:
                return li, s, e
            if s <= pos <= e:
                return li, s, e
    ls = lines_of(t)[-1]
    return len(lines_of(t)) - 1, ls[0], ls[1]


def line_of(t, pos):
    return line_bounds(t, pos)[0]


def clamp_normal(t, pos):
    """Vim Normal-mode invariant: cursor on a character, never past EOL."""
    if not t:
        return 0
    pos = max(0, min(pos, len(t)))
    _, s, e = line_bounds(t, pos)
    if e == s:
        return s
    return min(pos, e - 1)


def first_nonblank(t, ls):
    _, s, e = ls, None, None
    li, s, e = line_bounds(t, ls)
    i = s
    while i < e and t[i] in " \t":
        i += 1
    return i


def lc_of(t, pos):
    li, s, _ = line_bounds(t, pos)
    return [li, pos - s]


def _classes(t, big):
    out = []
    for c in t:
        if c in " \t\n\r":
            out.append("s")
        elif big:
            out.append("w")
        elif c == "_" or c.isalnum():
            out.append("w")
        else:
            out.append("p")
    return out


def word_starts(t, big=False):
    k = _classes(t, big)
    return [i for i in range(len(t)) if k[i] != "s" and (i == 0 or k[i - 1] == "s" or k[i - 1] != k[i])]


def word_ends(t, big=False):
    k = _classes(t, big)
    n = len(t)
    return [i for i in range(n) if k[i] != "s" and (i == n - 1 or k[i + 1] == "s" or k[i + 1] != k[i])]


def w_pos(t, p, big=False, n=1):
    for _ in range(n):
        nxt = [s for s in word_starts(t, big) if s > p]
        p = nxt[0] if nxt else len(t)
    return clamp_normal(t, p)


def b_pos(t, p, big=False, n=1):
    for _ in range(n):
        prv = [s for s in word_starts(t, big) if s < p]
        p = prv[-1] if prv else 0
    return clamp_normal(t, p)


def e_pos(t, p, big=False, n=1):
    for _ in range(n):
        nxt = [e for e in word_ends(t, big) if e > p]
        p = nxt[0] if nxt else max(0, len(t) - 1)
    return clamp_normal(t, p)


def ge_pos(t, p, big=False, n=1):
    for _ in range(n):
        prv = [e for e in word_ends(t, big) if e < p]
        p = prv[-1] if prv else 0
    return clamp_normal(t, p)


def iw_range(t, pos):
    if not t:
        return (0, 0)
    pos = clamp_normal(t, pos) if t[pos:pos + 1] == "\n" else min(pos, len(t) - 1)
    k = _classes(t, False)
    c = k[pos]
    s = pos
    while s > 0 and k[s - 1] == c and t[s - 1] != "\n":
        s -= 1
    e = pos
    while e + 1 < len(t) and k[e + 1] == c and t[e] != "\n":
        e += 1
    return (s, e + 1)


def aw_range(t, pos):
    s, e = iw_range(t, pos)
    _, ls, le = line_bounds(t, pos)
    j = e
    while j < le and t[j] in " \t":
        j += 1
    if j > e:
        return (s, j)
    j = s
    while j > ls and t[j - 1] in " \t":
        j -= 1
    return (j, e)


def quote_pairs(t, pos, q):
    _, ls, le = line_bounds(t, pos)
    idx = [i for i in range(ls, le) if t[i] == q]
    return [(idx[i], idx[i + 1]) for i in range(0, len(idx) - 1, 2)]


def quote_range(t, pos, q, inclusive):
    for o, c in quote_pairs(t, pos, q):
        if o < pos <= c or pos <= o:
            if not inclusive:
                return (o + 1, c)
            # a" includes the quotes plus trailing blanks on the line
            # (probed against Vim 9.1: da" removed the following space).
            e = c + 1
            _, _, le = line_bounds(t, pos)
            while e < le and t[e] in " \t":
                e += 1
            return (o, e)
    return iw_range(t, pos)


def bracket_pairs(t, oc, cc):
    stack, pairs = [], []
    for i, ch in enumerate(t):
        if ch == oc:
            stack.append(i)
        elif ch == cc and stack:
            pairs.append((stack.pop(), i))
    return pairs


def bracket_range(t, pos, oc, cc, inclusive):
    cand = [(o, c) for o, c in bracket_pairs(t, oc, cc) if o <= pos <= c]
    if not cand:
        return iw_range(t, pos)
    o, c = min(cand, key=lambda p: p[1] - p[0])
    return (o, c + 1) if inclusive else (o + 1, c)


def para_range(t, pos, inclusive):
    ls_lines = lines_of(t)
    li = line_of(t, pos)
    blank = t[ls_lines[li][0]:ls_lines[li][1]].strip(" \t") == ""
    a = li
    while a > 0 and (t[ls_lines[a - 1][0]:ls_lines[a - 1][1]].strip(" \t") == "") == blank:
        a -= 1
    b = li
    while b + 1 < len(ls_lines) and (t[ls_lines[b + 1][0]:ls_lines[b + 1][1]].strip(" \t") == "") == blank:
        b += 1
    start = ls_lines[a][0]
    # Linewise objects include the last line's break (when present), so
    # registers end with "\n" and deletes remove whole lines (Vim ip/ap).
    end = ls_lines[b][1] + (1 if b + 1 < len(ls_lines) else 0)
    if inclusive and not blank:
        # ap: include following blank lines (each with its line break)
        j = b
        while j + 1 < len(ls_lines) and t[ls_lines[j + 1][0]:ls_lines[j + 1][1]].strip(" \t") == "":
            j += 1
            end = ls_lines[j][1] + (1 if j + 1 < len(ls_lines) else 0)
        if j == b and b + 1 >= len(ls_lines):
            # Vim quirk (probed): ap reaching EOF takes the preceding
            # blank lines instead of following ones.
            while a > 0 and t[ls_lines[a - 1][0]:ls_lines[a - 1][1]].strip(" \t") == "":
                a -= 1
            start = ls_lines[a][0]
    return (start, end)


def sentence_range(t, pos, inclusive):
    bounds = []
    start = 0
    i = 0
    n = len(t)
    segs = []
    while i < n:
        if t[i] in ".!?" and (i + 1 >= n or t[i + 1] in " \t\n"):
            segs.append((start, i + 1))
            j = i + 1
            while j < n and t[j] in " \t\n":
                j += 1
            start = j
            i = j
        else:
            i += 1
    if start < n:
        segs.append((start, n))
    for (s, e) in segs:
        if s <= pos < e or (pos == e and e == n):
            if inclusive:
                j = e
                while j < n and t[j] in " \t":
                    j += 1
                return (s, j)
            return (s, e)
    return segs[0] if segs else (0, 0)


def seg_split(inner, base):
    """Split inner args by top-level commas. Returns raw (start,end) pairs (abs)."""
    segs, depth, s = [], 0, 0
    for i, ch in enumerate(inner):
        if ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
        elif ch == "," and depth == 0:
            segs.append((base + s, base + i))
            s = i + 1
    segs.append((base + s, base + len(inner)))
    return segs


def arg_range(t, pos, inclusive):
    pairs = []
    for oc, cc in [("(", ")"), ("[", "]"), ("{", "}")]:
        pairs += bracket_pairs(t, oc, cc)
    cand = [(o, c) for o, c in pairs if o < pos < c]
    if not cand:
        return iw_range(t, pos)
    o, c = min(cand, key=lambda p: p[1] - p[0])
    segs = seg_split(t[o + 1:c], o + 1)
    for idx, (s, e) in enumerate(segs):
        if s <= pos <= e or (idx == len(segs) - 1 and pos == e):
            cs, ce = s, e
            while cs < ce and t[cs] in " \t":
                cs += 1
            while ce > cs and t[ce - 1] in " \t":
                ce -= 1
            if not inclusive:
                return (cs, ce)
            if idx + 1 < len(segs):
                ns = segs[idx + 1][0]
                ne = ns
                while ne < segs[idx + 1][1] and t[ne] in " \t":
                    ne += 1
                return (cs, ne)
            if idx > 0:
                pe = segs[idx - 1][1]
                while pe > segs[idx - 1][0] and t[pe - 1] in " \t":
                    pe -= 1
                return (pe + 1, ce)
            return (cs, ce)
    return iw_range(t, pos)


def any_quote_range(t, pos, inclusive):
    best = None
    for q in ('"', "'", "`"):
        for o, c in quote_pairs(t, pos, q):
            if o < pos <= c:
                cand = (o, c)
                if best is None or (cand[1] - cand[0]) < (best[1] - best[0]):
                    best = cand
    if best is None:
        fwd = []
        for q in ('"', "'", "`"):
            for o, c in quote_pairs(t, pos, q):
                if o >= pos:
                    fwd.append((o, c))
        if fwd:
            best = min(fwd, key=lambda p: abs(p[0] - pos))
    if best is None:
        return iw_range(t, pos)
    o, c = best
    return (o, c + 1) if inclusive else (o + 1, c)


def any_bracket_range(t, pos, inclusive):
    pairs = []
    for oc, cc in [("(", ")"), ("[", "]"), ("{", "}")]:
        pairs += bracket_pairs(t, oc, cc)
    cand = [(o, c) for o, c in pairs if o <= pos <= c]
    if not cand:
        return iw_range(t, pos)
    o, c = min(cand, key=lambda p: p[1] - p[0])
    return (o, c + 1) if inclusive else (o + 1, c)


def del_range(t, rng):
    return t[:rng[0]] + t[rng[1]:]


def op_charwise(op, t, rng, pos, linewise=False):
    """Returns (new_text, cursor, mode, register_text)."""
    s, e = rng
    if linewise:
        # Linewise registers always end with a break (Vim marks
        # linewise-ness partly by that trailing newline).
        reg = t[s:e]
        if reg and not reg.endswith("\n"):
            reg += "\n"
        if op == "y":
            return t, clamp_normal(t, s), "normal", reg
        if op == "d":
            # Deleting through EOF also takes the preceding break
            # (Vim line model: "one\ntwo" dd on two -> "one").
            ds = s - 1 if (e >= len(t) and s > 0 and t[s - 1] == "\n") else s
            nt = t[:ds] + t[e:]
            if not nt:
                return nt, 0, "normal", reg
            _, dls, _ = line_bounds(nt, min(ds, len(nt)))
            return nt, first_nonblank(nt, dls), "normal", reg
    if op == "d":
        nt = del_range(t, rng)
        return nt, clamp_normal(nt, s) if nt else 0, "normal", t[s:e]
    if op == "c":
        nt = del_range(t, rng)
        _, ls, le = line_bounds(nt, min(s, len(nt))) if nt else (0, 0, 0)
        cur = min(s, le) if nt else 0
        return nt, cur, "insert", t[s:e]
    if op == "y":
        # Vim leaves the cursor on the first yanked character closest
        # to the start of the buffer (change.txt, probed with yiw/yb).
        return t, clamp_normal(t, s), "normal", t[s:e]
    if op == "gu":
        nt = t[:s] + t[s:e].lower() + t[e:]
        return nt, clamp_normal(nt, s), "normal", None
    if op == "gU":
        nt = t[:s] + t[s:e].upper() + t[e:]
        return nt, clamp_normal(nt, s), "normal", None
    if op == "g~":
        nt = t[:s] + t[s:e].swapcase() + t[e:]
        return nt, clamp_normal(nt, s), "normal", None
    raise ValueError(op)


def motion_range(op, t, pos, motion, count=1, big=False):
    """Charwise operator range for w/b/e/$/0/^ motions (Vim rules)."""
    _, ls, le = line_bounds(t, pos)
    if motion == "w":
        # Vim: dw/de never crosses the line break when the next word is on a
        # later line; deletion stops at end of line.
        p = pos
        for _ in range(count):
            nxt = [s for s in word_starts(t, big) if s > p]
            p = nxt[0] if nxt else len(t)
        end = le if (p > le or p == len(t)) else p
        end = max(end, pos)
        return (pos, end)
    if motion == "e":
        p = e_pos(t, pos, big, count)
        return (pos, min(p + 1, len(t)))
    if motion == "b":
        p = b_pos(t, pos, big, count)
        # Backward exclusive motions stop before the cursor character
        # (probed against Vim 9.1: db at a word start leaves it intact).
        return (p, pos)
    if motion == "$":
        li = line_of(t, pos)
        ls_lines = lines_of(t)
        li2 = min(li + count - 1, len(ls_lines) - 1)
        return (pos, ls_lines[li2][1])
    if motion == "0":
        return (ls, pos) if ls < pos else (pos, pos)
    if motion == "^":
        fn = first_nonblank(t, ls)
        return (fn, pos) if fn < pos else (pos, pos)
    raise ValueError(motion)


_counter = {}


def add(cat, needs, buffer_, cursor, keys, exp_buffer, exp_cursor,
        exp_mode="normal", mode="normal", live_mode=True, registers=None,
        sel_anchor=None, exp_sel_anchor=None, notes=None, id_prefix=None):
    n = _counter.get(id_prefix or cat, 0) + 1
    _counter[id_prefix or cat] = n
    case = {
        "id": "%s-%03d" % ((id_prefix or cat).replace("_", "-"), n),
        "category": cat,
        "needs": needs,
        "live_mode": live_mode,
        "buffer": buffer_,
        "cursor": cursor,
        "cursor_lc": lc_of(buffer_, cursor),
        "mode": mode,
        "keys": keys,
        "expect_buffer": exp_buffer,
        "expect_cursor": exp_cursor,
        "expect_cursor_lc": lc_of(exp_buffer, exp_cursor),
        "expect_mode": exp_mode,
    }
    if registers is not None:
        case["registers"] = registers
    if sel_anchor is not None:
        case["sel_anchor"] = sel_anchor
    if exp_sel_anchor is not None:
        case["expect_sel_anchor"] = exp_sel_anchor
    if notes:
        case["notes"] = notes
    CASES.append(case)
    return case


def split_lines(t):
    return t.split("\n")


def join_lines(ls):
    return "\n".join(ls)


def linewise_del(t, first, last):
    """Delete lines[first..last] inclusive. Returns (new_text, cursor)."""
    ls = split_lines(t)
    del ls[first:last + 1]
    nt = join_lines(ls)
    if not nt:
        return nt, 0
    nls = lines_of(nt)
    li = min(first, len(nls) - 1)
    return nt, first_nonblank(nt, nls[li][0])


def fnb_cursor(t, li):
    nls = lines_of(t)
    li = max(0, min(li, len(nls) - 1))
    return first_nonblank(t, nls[li][0])


# =========================================================================
# Live motions (needs=null): replayed by the harness against
# kestrel-editor::movement with Vim Normal-mode cursor clamping.
# All cases here: buffer unchanged, mode normal, expect_cursor = model.
# =========================================================================

BUF_M = "hello world foo\nbar baz qux\nlast line here"  # L0 0..15, L1 16..27, L2 28..42
BUF_I2 = "    indented code\n\tTabbed line\nplain line"
BUF_G = "long line here\nx\nanother line"


def _line_ls_le(t, line):
    return lines_of(t)[line]


def _hl_expect(t, pos, motion, count):
    # h/l never cross a line break in Vim.
    li, s, e = line_bounds(t, pos)
    if motion == "h":
        return max(s, pos - count)
    return min(pos + count, e - 1) if e > s else s


for pos in (0, 1, 3, 6, 14, 16, 20, 26):
    for n in (1, 2, 5):
        keys = (["%d" % n] if n > 1 else []) + ["h"]
        add("motions", None, BUF_M, pos, keys, BUF_M, _hl_expect(BUF_M, pos, "h", n), id_prefix="motion-h")
for pos in (0, 2, 6, 13, 14, 16, 25):
    for n in (1, 2, 5):
        keys = (["%d" % n] if n > 1 else []) + ["l"]
        add("motions", None, BUF_M, pos, keys, BUF_M, _hl_expect(BUF_M, pos, "l", n), id_prefix="motion-l")
for pos in (0, 1, 4, 5, 6, 11, 12, 14, 16, 20, 26):
    for n in (1, 2, 3):
        keys = (["%d" % n] if n > 1 else []) + ["w"]
        add("motions", None, BUF_M, pos, keys, BUF_M, w_pos(BUF_M, pos, False, n), id_prefix="motion-w")
for pos in (6, 11, 12, 16, 22, 28, 35, 41):
    for n in (1, 2, 3):
        keys = (["%d" % n] if n > 1 else []) + ["b"]
        add("motions", None, BUF_M, pos, keys, BUF_M, b_pos(BUF_M, pos, False, n), id_prefix="motion-b")
for pos in (0, 4, 14, 16, 25, 28, 40):
    add("motions", None, BUF_M, pos, ["0"], BUF_M, _line_ls_le(BUF_M, line_of(BUF_M, pos))[0], id_prefix="motion-0")
    add("motions", None, BUF_M, pos, ["$"], BUF_M, _line_ls_le(BUF_M, line_of(BUF_M, pos))[1] - 1, id_prefix="motion-dollar")
for (pos, n) in ((2, 2), (16, 2), (0, 3), (5, 2)):
    li = min(line_of(BUF_M, pos) + n - 1, len(lines_of(BUF_M)) - 1)
    exp = _line_ls_le(BUF_M, li)[1] - 1
    add("motions", None, BUF_M, pos, ["%d" % n, "$"], BUF_M, exp, id_prefix="motion-count-dollar")
for (pos, exp) in ((6, 4), (4, 4), (21, 19), (19, 19)):
    add("motions", None, BUF_I2, pos, ["^"], BUF_I2, exp, id_prefix="motion-caret")


def _jk_expect(t, pos, motion, n):
    ls_lines = lines_of(t)
    li = line_of(t, pos)
    col = pos - ls_lines[li][0]
    if motion == "j":
        li2 = min(li + n, len(ls_lines) - 1)
    else:
        li2 = max(li - n, 0)
    s2, e2 = ls_lines[li2]
    if e2 == s2:
        return s2
    return min(s2 + col, e2 - 1)


for pos in (0, 5, 14, 18, 26):
    for n in (1, 2):
        keys = (["%d" % n] if n > 1 else []) + ["j"]
        add("motions", None, BUF_M, pos, keys, BUF_M, _jk_expect(BUF_M, pos, "j", n), id_prefix="motion-j")
for pos in (35, 41, 20, 16):
    for n in (1, 2):
        keys = (["%d" % n] if n > 1 else []) + ["k"]
        add("motions", None, BUF_M, pos, keys, BUF_M, _jk_expect(BUF_M, pos, "k", n), id_prefix="motion-k")
# gj/gk: Will sets nowrap, so with no count gj==j and gk==k (expr mapping).
for (pos, n, m) in ((3, 1, "j"), (0, 2, "j"), (35, 1, "k"), (40, 2, "k")):
    keys = (["%d" % n] if n > 1 else []) + ["g", m]
    add("motions", None, BUF_M, pos, keys, BUF_M, _jk_expect(BUF_M, pos, m, n), id_prefix="motion-gjk")
# Goal-column memory across a short line (movement crate behaviour = Vim).
add("motions", None, BUF_G, 4, ["j", "j"], BUF_G, 21, id_prefix="motion-goalcol")
add("motions", None, BUF_G, 21, ["k", "k"], BUF_G, 4, id_prefix="motion-goalcol")
# jj in Normal mode is just j twice (the jj escape is insert-mode only).
add("motions", None, BUF_M, 0, ["j", "j"], BUF_M, 28, id_prefix="motion-normal-jj")
# gg / G land on first non-blank of the target line.
add("motions", None, BUF_M, 20, ["g", "g"], BUF_M, 0, id_prefix="motion-gg")
add("motions", None, BUF_I2, 35, ["g", "g"], BUF_I2, 4, id_prefix="motion-gg")
add("motions", None, BUF_M, 0, ["G"], BUF_M, 28, id_prefix="motion-G")
add("motions", None, BUF_I2, 0, ["G"], BUF_I2, fnb_cursor(BUF_I2, 2), id_prefix="motion-G")
for (n, exp) in ((1, 0), (2, 16), (3, 28), (99, 28)):
    add("motions", None, BUF_M, 20, list(str(n)) + ["G"], BUF_M, exp, id_prefix="motion-count-G")
    add("motions", None, BUF_M, 20, list(str(n)) + ["g", "g"], BUF_M, exp if n > 1 else 0, id_prefix="motion-count-gg")
# 5j with a count is real lines (Will's expr mapping), not screen lines.
BUF_7 = "\n".join("line%d" % i for i in range(7))
add("motions", None, BUF_7, 0, ["5", "j"], BUF_7, lines_of(BUF_7)[5][0], id_prefix="motion-5j")
add("motions", None, BUF_7, lines_of(BUF_7)[6][0], ["5", "k"], BUF_7, lines_of(BUF_7)[1][0], id_prefix="motion-5k")
# Count parsing: "10" is a count, a lone "0" is the line-start motion.
BUFL = "a" * 20 + " bbbb"
add("motions", None, BUFL, 0, ["1", "0", "l"], BUFL, 10, id_prefix="motion-count10")
add("motions", None, BUFL, 0, ["1", "0", "0", "l"], BUFL, 24, id_prefix="motion-count100")
add("motions", None, BUFL, 15, ["0"], BUFL, 0, id_prefix="motion-count10")
# Empty and single-char buffers: every motion is a no-op at 0.
for tok in (["h"], ["l"], ["w"], ["b"], ["0"], ["$"], ["j"], ["k"], ["g", "g"], ["G"]):
    add("motions", None, "", 0, list(tok), "", 0, id_prefix="motion-empty")
for tok in (["l"], ["w"], ["$"], ["j"]):
    add("motions", None, "a", 0, list(tok), "a", 0, id_prefix="motion-single")
# Trailing newline: last line is empty; G/j land at its column 0 (= len).
BUFT = "ab\ncd\n"
add("motions", None, BUFT, 0, ["G"], BUFT, 6, id_prefix="motion-trailnl")
add("motions", None, BUFT, 4, ["j"], BUFT, 6, id_prefix="motion-trailnl")
add("motions", None, BUFT, 6, ["g", "g"], BUFT, 0, id_prefix="motion-trailnl")
# Unicode grapheme steps (hand-computed; movement crate is authoritative).
BUCU = "ae\u0301bc"  # graphemes: a | e+U+0301 | b | c  (5 chars)
for (pos, keys, exp) in ((0, ["l"], 1), (1, ["l"], 3), (0, ["l", "l"], 3), (3, ["h"], 1), (1, ["h"], 0)):
    add("motions", None, BUCU, pos, keys, BUCU, exp, id_prefix="motion-unicode")
FAM = "\U0001F468\u200d\U0001F469\u200d\U0001F467\u200d\U0001F466"  # 1 grapheme, 7 chars
BUZ = "x" + FAM + "y"  # x0, family 1..8, y8 ; len 9
for (pos, keys, exp) in ((0, ["l"], 1), (0, ["l", "l"], 8), (0, ["l", "l", "l"], 8), (8, ["h"], 1), (1, ["h"], 0)):
    add("motions", None, BUZ, pos, keys, BUZ, exp, id_prefix="motion-unicode")


# =========================================================================
# Motions not yet in the vim crate (needs #22). Buffer unchanged.
# =========================================================================
for pos in (0, 3, 5, 6, 12, 16, 20):
    for n in (1, 2):
        keys = (["%d" % n] if n > 1 else []) + ["e"]
        add("motions", "22", BUF_M, pos, keys, BUF_M, e_pos(BUF_M, pos, False, n), id_prefix="motion-e")
for pos in (0, 5, 6, 16):
    add("motions", "22", BUF_M, pos, ["E"], BUF_M, e_pos(BUF_M, pos, True, 1), id_prefix="motion-E")
for pos in (6, 12, 20, 28, 41):
    add("motions", "22", BUF_M, pos, ["g", "e"], BUF_M, ge_pos(BUF_M, pos, False, 1), id_prefix="motion-ge")
for pos in (0, 5, 6, 16):
    add("motions", "22", BUF_M, pos, ["W"], BUF_M, w_pos(BUF_M, pos, True, 1), id_prefix="motion-W")
for pos in (12, 20, 28):
    add("motions", "22", BUF_M, pos, ["B"], BUF_M, b_pos(BUF_M, pos, True, 1), id_prefix="motion-B")
for pos in (28, 35):
    add("motions", "22", BUF_M, pos, ["g", "E"], BUF_M, ge_pos(BUF_M, pos, True, 1), id_prefix="motion-gE")
BUF_P = "aa++bb -- cc"
for (pos, tok, fn) in ((0, "e", lambda p: e_pos(BUF_P, p, False, 1)), (1, "e", lambda p: e_pos(BUF_P, p, False, 1)),
                       (4, "w", lambda p: w_pos(BUF_P, p, False, 1)), (4, "W", lambda p: w_pos(BUF_P, p, True, 1)),
                       (7, "b", lambda p: b_pos(BUF_P, p, False, 1)), (4, "e", lambda p: e_pos(BUF_P, p, False, 1))):
    add("motions", "22", BUF_P, pos, [tok], BUF_P, fn(pos), id_prefix="motion-punct")
BUF_F = "axbxxc dxexf"
for (pos, keys, exp, note) in (
        (0, ["f", "x"], 1, None), (0, ["2", "f", "x"], 3, None), (0, ["f", "z"], 0, "not found: no move"),
        (8, ["F", "x"], 4, None), (0, ["t", "x"], 0, None), (8, ["T", "x"], 5, None),
        (0, ["f", "x", ";"], 3, None), (3, ["f", "x", ";"], 8, None), (1, ["f", "x", ","], 1, "no previous x: stay"),
        (10, ["F", "x"], 8, None), (10, ["F", "x", ";"], 4, None), (10, ["F", "x", ","], 10, None),
        (2, ["3", "f", "x"], 8, None), (11, ["F", "f"], 11, "no f before cursor: motion fails, cursor stays")):
    add("motions", "22", BUF_F, pos, keys, BUF_F, exp, id_prefix="motion-find", notes=note)
BUF_PC = "f(a, (b, c), d)"
for (pos, exp, note) in ((1, 14, None), (5, 10, None), (10, 5, None), (14, 1, None),
                          (2, 10, "not on a bracket: % jumps to the match of the next bracket forward"),
                          (9, 5, "not on a bracket: % jumps to the match of the next bracket forward")):
    add("motions", "22", BUF_PC, pos, ["%"], BUF_PC, exp, id_prefix="motion-percent", notes=note)
BUF_PARA = "one\ntwo\n\nthree\nfour\n\nfive"
for (pos, tok, exp) in ((0, "}", 8), (9, "}", 20), (24, "}", 24), (24, "{", 20), (9, "{", 8), (0, "{", 0)):
    add("motions", "22", BUF_PARA, pos, [tok], BUF_PARA, exp, id_prefix="motion-para",
        notes="paragraph motions land on the empty line (Vim motion semantics)")
for (pos, keys, exp) in ((0, ["5", "|"], 4), (0, ["1", "|"], 0), (3, ["4", "0", "|"], 14)):
    add("motions", "22", BUF_M, pos, keys, BUF_M, exp, id_prefix="motion-column",
        notes="| goes to 1-based column {count} (Vim motion.txt), clamped to the last char; corrected 2026-12-15 parity audit: 5| is offset 4, not 5")


# =========================================================================
# Operators x motions / text objects (needs #51).
# =========================================================================
def add_op(cat, op, keys, t, pos, rng, needs="51", notes=None, id_prefix=None, linewise=False):
    nt, cur, mode, reg = op_charwise(op, t, rng, pos, linewise=linewise)
    regs = {'"': reg} if reg is not None else None
    if op == "y" and reg is not None:
        regs["0"] = reg
    add(cat, needs, t, pos, keys, nt, cur, exp_mode=mode, live_mode=(mode == "normal"),
        registers=regs, notes=notes, id_prefix=id_prefix)


T1 = "hello world foo bar"
for op in ("d", "c", "y"):
    for motion in ("w", "e"):
        for pos in (0, 3, 6):
            # cw/cW behave like ce/cE in Vim (no trailing whitespace).
            eff = "e" if (op == "c" and motion == "w") else motion
            add_op("operators", op, [op, motion], T1, pos, motion_range(op, T1, pos, eff), id_prefix="op-%s%s" % (op, motion))
    for pos in (6, 12):
        add_op("operators", op, [op, "b"], T1, pos, motion_range(op, T1, pos, "b"), id_prefix="op-%sb" % op)
    for pos in (0, 6):
        add_op("operators", op, [op, "$"], T1, pos, motion_range(op, T1, pos, "$"), id_prefix="op-%sdollar" % op)
    add_op("operators", op, [op, "0"], T1, 9, motion_range(op, T1, 9, "0"), id_prefix="op-%s0" % op)
# Count placement: d2w == 2dw (multiplied), 2db, d2e.
for (keys, motion, n) in ((["2", "d", "w"], "w", 2), (["d", "2", "w"], "w", 2), (["3", "d", "w"], "w", 3),
                          (["d", "3", "w"], "w", 3), (["2", "d", "b"], "b", 2), (["d", "2", "e"], "e", 2)):
    add_op("operators", "d", keys, T1, 0 if motion != "b" else 18,
           motion_range("d", T1, 0 if motion != "b" else 18, motion, n), id_prefix="op-count")
# dw at end of line stops at the line break (Vim special case).
TE = "hello world\nnext line"
add_op("operators", "d", ["d", "w"], TE, 6, motion_range("d", TE, 6, "w"), id_prefix="op-dw-eol",
       notes="dw deletes to end of line, not across the break")
add_op("operators", "d", ["d", "w"], TE, 17, motion_range("d", TE, 17, "w"), id_prefix="op-dw-eol")
add_op("operators", "y", ["y", "w"], TE, 6, motion_range("y", TE, 6, "w"), id_prefix="op-yw-eol")
add_op("operators", "c", ["c", "w"], TE, 6, motion_range("c", TE, 6, "e"), id_prefix="op-cw-eol")
# No-op operator motions at boundaries. db at the buffer start fails
# in Vim (b cannot move): nothing is deleted and the register is empty.
add("operators", "51", T1, 0, ["d", "b"], T1, 0, live_mode=True,
    registers={'"': ""}, notes="b at buffer start fails: operator beeps, text unchanged (probed)",
    id_prefix="op-db-top")
add_op("operators", "d", ["d", "0"], T1, 0, motion_range("d", T1, 0, "0"), id_prefix="op-d0-top")
BUFI = "    indented code here"
for op in ("d", "c"):
    add_op("operators", op, [op, "^"], BUFI, 10, motion_range(op, BUFI, 10, "^"), id_prefix="op-%scaret" % op)
    add_op("operators", op, [op, "0"], BUFI, 10, motion_range(op, BUFI, 10, "0"), id_prefix="op-%s0i" % op)

T2 = "alpha beta,gamma delta"
objs2 = [("iw", lambda p: iw_range(T2, p), 7), ("aw", lambda p: aw_range(T2, p), 7),
         ("iw", lambda p: iw_range(T2, p), 10), ("aw", lambda p: aw_range(T2, p), 15),
         ("iw", lambda p: iw_range(T2, p), 17)]
for op in ("d", "y", "c"):
    for (oname, fn, pos) in objs2:
        add_op("text-objects", op, [op, "i" if oname == "iw" else "a", oname[1]], T2, pos, fn(pos),
               id_prefix="obj-%s%s" % (op, oname))
T3 = 'say "hello world" loudly please'
for op in ("d", "y", "c"):
    for (oname, incl) in (('"', False), ('a"', True)):
        for pos in (5, 9, 4):
            add_op("text-objects", op, [op] + (["a"] if incl else ["i"]) + ['"'], T3, pos,
                   quote_range(T3, pos, '"', incl), id_prefix="obj-quote")
T3B = "say 'hello world' loudly"
for op in ("d", "y"):
    add_op("text-objects", op, [op, "i", "'"], T3B, 8, quote_range(T3B, 8, "'", False), id_prefix="obj-squote")
    add_op("text-objects", op, [op, "a", "'"], T3B, 8, quote_range(T3B, 8, "'", True), id_prefix="obj-squote")
T4 = "fn compute(alpha, beta) { return alpha + beta; }"
p_alpha, p_beta, p_ret = T4.index("alpha") + 1, T4.index("beta") + 1, T4.index("return") + 2
for op in ("d", "y", "c"):
    for pos in (p_alpha, p_beta):
        add_op("text-objects", op, [op, "i", "("], T4, pos, bracket_range(T4, pos, "(", ")", False), id_prefix="obj-paren")
        add_op("text-objects", op, [op, "a", "("], T4, pos, bracket_range(T4, pos, "(", ")", True), id_prefix="obj-paren")
    add_op("text-objects", op, [op, "i", "{"], T4, p_ret, bracket_range(T4, p_ret, "{", "}", False), id_prefix="obj-brace")
    add_op("text-objects", op, [op, "a", "{"], T4, p_ret, bracket_range(T4, p_ret, "{", "}", True), id_prefix="obj-brace")
add_op("text-objects", "d", ["d", "i", "("], T4, 10, bracket_range(T4, 10, "(", ")", False), id_prefix="obj-paren-on")
add_op("text-objects", "d", ["d", "a", "{"], T4, 24, bracket_range(T4, 24, "{", "}", True), id_prefix="obj-brace-on")
T5 = "arr = [10, 20, 30]; end"
p_20 = T5.index("20") + 1
for op in ("d", "y", "c"):
    add_op("text-objects", op, [op, "i", "["], T5, p_20, bracket_range(T5, p_20, "[", "]", False), id_prefix="obj-bracket")
    add_op("text-objects", op, [op, "a", "["], T5, p_20, bracket_range(T5, p_20, "[", "]", True), id_prefix="obj-bracket")
T6 = "first para line\nsecond line\n\nnext para here\nmore text"
for op in ("d", "y"):
    for pos in (2, T6.index("next") + 2):
        eof_notes = "paragraph at EOF: Vim line semantics (probed)" if pos > 2 else None
        add_op("text-objects", op, [op, "i", "p"], T6, pos, para_range(T6, pos, False),
               id_prefix="obj-para", linewise=True, notes=eof_notes)
        add_op("text-objects", op, [op, "a", "p"], T6, pos, para_range(T6, pos, True),
               id_prefix="obj-para", linewise=True, notes=eof_notes)
T7 = "One sentence. Two sentence! Three here?"
for op in ("d", "y", "c"):
    for pos in (5, 16, 30):
        add_op("text-objects", op, [op, "i", "s"], T7, pos, sentence_range(T7, pos, False), id_prefix="obj-sent")
add_op("text-objects", "d", ["d", "a", "s"], T7, 16, sentence_range(T7, 16, True), id_prefix="obj-sent")
add_op("text-objects", "y", ["y", "a", "s"], T7, 5, sentence_range(T7, 5, True), id_prefix="obj-sent")

# Linewise operators (needs #51). BUF_L lines start at 0,4,8,14,20.
BUF_L = "one\ntwo\nthree\nfour\nfive"
for (first, last, pos, keys, note) in (
        (2, 2, 10, ["d", "d"], None), (3, 4, 16, ["2", "d", "d"], None), (3, 4, 15, ["5", "d", "d"], None),
        (4, 4, 22, ["d", "d"], None), (0, 0, 0, ["d", "d"], "first line")):
    nt, cur = linewise_del(BUF_L, first, last)
    reg = join_lines(split_lines(BUF_L)[first:last + 1]) + "\n"
    add("operators", "51", BUF_L, pos, keys, nt, cur, live_mode=True,
        registers={'"': reg}, notes=note, id_prefix="op-dd")
nt, cur = linewise_del("only", 0, 0)
add("operators", "51", "only", 2, ["d", "d"], nt, cur, live_mode=True, registers={'"': "only\n"}, id_prefix="op-dd")
for (first, last, pos, keys, note) in (
        (1, 1, 5, ["c", "c"], None), (0, 1, 1, ["2", "c", "c"], None), (2, 4, 10, ["3", "c", "c"], None)):
    ls = split_lines(BUF_L)
    deleted = ls[first:last + 1]
    ls[first:last + 1] = [""]
    nt = join_lines(ls)
    cur = lines_of(nt)[first][0]
    reg = "\n".join(deleted) + "\n"
    add("operators", "51", BUF_L, pos, keys, nt, cur, exp_mode="insert", live_mode=False,
        registers={'"': reg}, notes=note, id_prefix="op-cc")
BUF_I3 = "def f():\n    indented\n    more\nend"
ls = split_lines(BUF_I3)
ls[1:2] = ["    "]
add("operators", "51", BUF_I3, 13, ["c", "c"], join_lines(ls), 13, exp_mode="insert", live_mode=False,
    notes="verify: cc retains the deleted line's indent", id_prefix="op-cc")
for (pos, keys, regline) in ((10, ["y", "y"], "three"), (9, ["2", "y", "y"], "three\nfour")):
    add("operators", "51", BUF_L, pos, keys, BUF_L, pos, live_mode=True,
        registers={'"': regline + "\n", "0": regline + "\n"}, id_prefix="op-yy")
SW = "    "
for (first, last, pos, keys) in ((1, 1, 6, [">", ">"]), (0, 2, 1, ["3", ">", ">"]), (2, 2, 12, [">", ">"]), (0, 1, 2, ["2", ">", ">"])):
    ls = split_lines(BUF_L)
    for i in range(first, last + 1):
        ls[i] = SW + ls[i]
    nt = join_lines(ls)
    add("operators", "51", BUF_L, pos, keys, nt, fnb_cursor(nt, first), live_mode=True, id_prefix="op-shift-right")
for (t, li, pos, exp_line) in ((BUF_I3, 1, 13, "indented"), (BUF_I3, 2, 26, "more"), ("  two\n    four\nend", 0, 3, "two")):
    ls = split_lines(t)
    li2 = line_of(t, pos)
    stripped = ls[li2].lstrip(" ")
    removed = min(len(ls[li2]) - len(stripped), 4)
    ls[li2] = ls[li2][removed:]
    nt = join_lines(ls)
    add("operators", "51", t, pos, ["<", "<"], nt, fnb_cursor(nt, li2), live_mode=True, id_prefix="op-shift-left")
for (first, last, pos, keys) in ((1, 2, 4, ["d", "j"]), (1, 2, 10, ["d", "k"]), (0, 3, 0, ["d", "3", "j"]), (1, 4, 4, ["d", "G"]), (0, 2, 10, ["d", "g", "g"])):
    nt, cur = linewise_del(BUF_L, first, last)
    reg = join_lines(split_lines(BUF_L)[first:last + 1]) + "\n"
    add("operators", "51", BUF_L, pos, keys, nt, cur, live_mode=True, registers={'"': reg}, id_prefix="op-linewise")

# Case operators gu/gU/g~ (needs #51).
TC = "hello World foo"
for (op, motion, pos, rng) in (
        ("gu", "w", 0, motion_range("gu", TC, 0, "w")), ("gU", "w", 0, motion_range("gU", TC, 0, "w")),
        ("g~", "w", 6, motion_range("g~", TC, 6, "w")), ("gu", "$", 6, motion_range("gu", TC, 6, "$")),
        ("gU", "0", 9, motion_range("gU", TC, 9, "0")), ("gu", "aw", 8, aw_range(TC, 8)),
        ("g~", "iw", 8, iw_range(TC, 8)), ("gu", "e", 0, motion_range("gu", TC, 0, "e"))):
    keys = ([op[0], op[1]] if op.startswith("g") else [op]) + ([motion] if len(motion) == 1 else ["i" if motion == "iw" else "a", motion[1]])
    add_op("operators", op, keys, TC, pos, rng, id_prefix="op-case")
for (op, pos) in (("gu", 6), ("gU", 6), ("g~", 0)):
    li = line_of(BUF_L, pos)
    nt, cur, mode, _ = op_charwise(op, BUF_L, (lines_of(BUF_L)[li][0], lines_of(BUF_L)[li][1]), pos)
    add("operators", "51", BUF_L, pos, ["g", op[1], op[1]], nt, cur, live_mode=True, id_prefix="op-case-line")
# Character-wise misc operators (needs #51).
for (t, pos, keys, nt, cur, mode, reg) in (
        ("abc", 0, ["x"], "bc", 0, "normal", "a"), ("abcdef", 1, ["3", "x"], "aef", 1, "normal", "bcd"),
        ("abc", 2, ["x"], "ab", 1, "normal", "c"), ("abc", 2, ["X"], "ac", 1, "normal", "b"),
        ("abcd", 3, ["2", "X"], "ad", 1, "normal", "bc"),
        ("abc", 1, ["r", "X"], "aXc", 1, "normal", None), ("abcd", 0, ["3", "r", "x"], "xxxd", 2, "normal", None),
        ("abc", 0, ["s"], "bc", 0, "insert", "a"), ("abcd", 1, ["2", "s"], "ad", 1, "insert", "bc"),
        ("hello", 1, ["~"], "hEllo", 2, "normal", None), ("hello", 0, ["3", "~"], "HELlo", 3, "normal", None),
        ("one\ntwo\nthree", 2, ["J"], "one two\nthree", 3, "normal", None),
        ("one\ntwo\nthree", 8, ["J"], "one\ntwo\nthree", 8, "normal", None)):
    regs = {'"': reg} if reg else None
    add("operators", "51", t, pos, keys, nt, cur, exp_mode=mode, live_mode=(mode == "normal"),
        registers=regs, id_prefix="op-misc")
ls = split_lines(BUF_L)
ls[1] = ""
add("operators", "51", BUF_L, 5, ["S"], join_lines(ls), 4, exp_mode="insert", live_mode=False,
    registers={'"': "two\n"}, notes="S == cc for one line", id_prefix="op-misc")


# =========================================================================
# Registers (needs #51). Linewise register text carries a trailing "\n";
# {'"': None} asserts the unnamed register is untouched (black hole).
# =========================================================================
R1 = "alpha\nbeta\ngamma"
add("registers", "51", R1, 0, ["y", "y", "p"], "alpha\nalpha\nbeta\ngamma", 6,
    registers={'"': "alpha\n", "0": "alpha\n"}, id_prefix="reg-yyp")
add("registers", "51", R1, 0, ["j", "y", "y", "p"], "alpha\nbeta\nbeta\ngamma", 11,
    registers={'"': "beta\n", "0": "beta\n"}, id_prefix="reg-yyp2")
add("registers", "51", R1, 0, ["d", "d", "p"], "beta\nalpha\ngamma", 5,
    registers={'"': "alpha\n"}, id_prefix="reg-ddp")
add("registers", "51", R1, 0, ['"', "a", "y", "y", '"', "a", "p"], "alpha\nalpha\nbeta\ngamma", 6,
    registers={"a": "alpha\n", '"': "alpha\n", "0": None},
    notes="explicit-register yank leaves \"0 untouched (change.txt; probed)", id_prefix="reg-named")
add("registers", "51", R1, 6, ['"', "a", "d", "d"], "alpha\ngamma", 6,
    registers={"a": "beta\n", '"': "beta\n"}, id_prefix="reg-named-del")
add("registers", "51", R1, 6, ['"', "_", "d", "d"], "alpha\ngamma", 6,
    registers={'"': None}, notes="black-hole register: unnamed untouched", id_prefix="reg-blackhole")
add("registers", "51", R1, 0, ['"', "+", "y", "y"], R1, 0,
    registers={"+": "alpha\n"}, notes="system clipboard register (unnamedplus in Will's config)", id_prefix="reg-plus")
add("registers", "51", "hello world", 0, ["d", "w", "p"], "whello orld", 6,
    registers={'"': "hello "}, id_prefix="reg-dwp")
_reg = "hello "
_nt = "h" + _reg * 3 + "ello world"
add("registers", "51", "hello world", 0, ["y", "w", "3", "p"], _nt, 1 + len(_reg) * 3 - 1,
    registers={'"': _reg, "0": _reg}, id_prefix="reg-3p")
add("registers", "51", R1, 0, ["y", "y", "j", "d", "d", '"', "0", "p"], "alpha\ngamma\nalpha", 12,
    registers={"0": "alpha\n", '"': "beta\n"}, id_prefix="reg-yank0")
add("registers", "51", R1, 0, ['"', "a", "y", "y", "j", '"', "A", "y", "y"], R1, 6,
    registers={"a": "alpha\nbeta\n", '"': "alpha\nbeta\n", "0": None},
    notes="append: unnamed holds the full appended text; \"0 untouched (change.txt; probed)",
    id_prefix="reg-append")
add("registers", "51", "hello world", 0, ['"', "_", "d", "w"], "world", 0,
    registers={'"': None}, notes="black-hole delete keeps unnamed register", id_prefix="reg-blackhole")

# =========================================================================
# Dot-repeat (needs #51) and basic undo interplay.
# =========================================================================
add("registers", "51", "one two three four", 0, ["d", "w", "w", "."], "two four", 4, id_prefix="dot-dw")
add("registers", "51", "cat dog bird", 0, ["c", "i", "w", "f", "o", "x", "<Esc>", "w", "."], "fox fox bird", 6,
    id_prefix="dot-ciw")
add("registers", "51", "abcdef", 0, ["x", ".", "l", "."], "cef", 1, id_prefix="dot-x")
add("registers", "51", "l1\nl2\nl3", 0, ["y", "y", "p", "."], "l1\nl1\nl1\nl2\nl3", 6,
    registers={'"': "l1\n", "0": "l1\n"}, id_prefix="dot-yyp")
add("registers", "51", "a\nb\nc\nd", 0, ["d", "d", "."], "c\nd", 0, registers={'"': "b\n"}, id_prefix="dot-dd")
add("registers", "51", "a b c d e f", 0, ["2", "d", "w", "."], "e f", 0,
    registers={'"': "c d "}, id_prefix="dot-count")
add("registers", "51", "hello world", 0, ["c", "w", "b", "y", "e", "<Esc>", "w", "."], "bye bye", 6, id_prefix="dot-cw")
add("registers", "51", "HELLO WORLD FOO", 0, ["g", "u", "w", "w", "."], "hello world FOO", 6, id_prefix="dot-guw")
_nt = "    one\n    two\nthree\nfour\nfive"
add("registers", "51", BUF_L, 0, [">", ">", "j", "."], _nt, fnb_cursor(_nt, 1),
    notes="shiftwidth=4 assumed; verify against IdeaVim default in #51", id_prefix="dot-shift")
add("registers", "51", "hello world", 0, ["d", "w", "u"], "hello world", 0,
    notes="verify: undo cursor placement after dw", id_prefix="undo-dw")
add("registers", "51", "abcdef", 2, ["x", "u"], "abcdef", 2,
    notes="verify: undo cursor placement after x", id_prefix="undo-x")

# =========================================================================
# Visual modes (needs #52). sel_anchor records the fixed end.
# =========================================================================
BV = BUF_M
add("visual", "52", BV, 0, ["v", "l", "l"], BV, 2, exp_mode="visual", live_mode=None,
    sel_anchor=0, exp_sel_anchor=0, id_prefix="vis-vll")
add("visual", "52", BV, 0, ["v", "3", "w"], BV, w_pos(BV, 0, False, 3), exp_mode="visual", live_mode=None,
    sel_anchor=0, exp_sel_anchor=0, id_prefix="vis-v3w")
add("visual", "52", BV, 16, ["V", "j"], BV, 28, exp_mode="visual_line", live_mode=None,
    sel_anchor=16, exp_sel_anchor=16, id_prefix="vis-Vj")
add("visual", "52", BV, 0, ["V", "2", "j"], BV, 28, exp_mode="visual_line", live_mode=None,
    sel_anchor=0, exp_sel_anchor=0, id_prefix="vis-V2j")
add("visual", "52", BV, 6, ["v", "l", "l", "o"], BV, 6, exp_mode="visual", live_mode=None,
    sel_anchor=6, exp_sel_anchor=8, id_prefix="vis-o")
add("visual", "52", BV, 0, ["v", "l", "<Esc>", "g", "v"], BV, 1, exp_mode="visual", live_mode=None,
    sel_anchor=0, exp_sel_anchor=0, id_prefix="vis-gv")
add("visual", "52", BV, 0, ["v", "l", "l", "d"], "lo world foo\nbar baz qux\nlast line here", 0,
    exp_mode="normal", live_mode=None, sel_anchor=0, registers={'"': "hel"}, id_prefix="vis-d")
add("visual", "52", BV, 0, ["v", "l", "l", "y"], BV, 0, exp_mode="normal", live_mode=None,
    sel_anchor=0, registers={'"': "hel", "0": "hel"},
    notes="visual yank leaves the cursor at the selection start (probed Vim)", id_prefix="vis-y")
add("visual", "52", BV, 16, ["V", "d"], "hello world foo\nlast line here", 16,
    exp_mode="normal", live_mode=None, sel_anchor=16, registers={'"': "bar baz qux\n"}, id_prefix="vis-Vd")
_nt = "hello world foo\n    bar baz qux\n    last line here"
add("visual", "52", BV, 16, ["v", "j", ">"], _nt, lines_of(_nt)[2][0], exp_mode="visual", live_mode=None,
    sel_anchor=16, exp_sel_anchor=16,
    notes="xnoremap > >gv: shifts the touched lines and reselects them; cursor at start of last shifted line; shiftwidth=4 assumed (probed Vim)", id_prefix="vis-shift")
BV2 = "    one\n    two\n    three"
add("visual", "52", BV2, 0, ["V", "j", "<", ">"], BV2, lines_of(BV2)[1][0], exp_mode="visual_line", live_mode=None,
    sel_anchor=0, exp_sel_anchor=0,
    notes="< then > with <gv/>gv reselect restores the indent; cursor stays at line start (probed Vim)", id_prefix="vis-shift2")
add("visual", "52", BV, 0, ["<C-v>", "j", "j"], BV, 28, exp_mode="visual_block", live_mode=None,
    sel_anchor=0, exp_sel_anchor=0, notes="visual-block variant lands with #52 (multi-cursor)", id_prefix="vis-block")
_nt = "+hello world foo\n+bar baz qux\nlast line here"
add("visual", "52", BV, 0, ["<C-v>", "j", "I", "+", "<Esc>"], _nt, 0, exp_mode="normal", live_mode=None,
    sel_anchor=0, notes="block insert at column 0; verify cursor after <Esc>", id_prefix="vis-block-I")
add("visual", "52", BV, 0, ["v", "2", "j"], BV, 28, exp_mode="visual", live_mode=None,
    sel_anchor=0, exp_sel_anchor=0, id_prefix="vis-v2j")
_sr, _er = iw_range(BV, 1)
add("visual", "52", BV, 1, ["v", "i", "w"], BV, _er - 1, exp_mode="visual", live_mode=None,
    sel_anchor=1, exp_sel_anchor=_sr, id_prefix="vis-viw")
_sr, _er = aw_range(BV, 1)
add("visual", "52", BV, 1, ["v", "a", "w"], BV, _er - 1, exp_mode="visual", live_mode=None,
    sel_anchor=1, exp_sel_anchor=_sr, id_prefix="vis-vaw")
_sr, _er = quote_range(T3, 7, '"', False)
add("visual", "52", T3, 7, ["v", "i", '"'], T3, _er - 1, exp_mode="visual", live_mode=None,
    sel_anchor=7, exp_sel_anchor=_sr, id_prefix="vis-viq")
_sr, _er = bracket_range(T4, p_alpha, "(", ")", True)
add("visual", "52", T4, p_alpha, ["v", "a", "("], T4, _er - 1, exp_mode="visual", live_mode=None,
    sel_anchor=p_alpha, exp_sel_anchor=_sr, id_prefix="vis-va-paren")
_sr, _er = para_range(T6, 2, False)
add("visual", "52", T6, 2, ["v", "i", "p"], T6, lines_of(T6)[1][0], exp_mode="visual_line", live_mode=None,
    sel_anchor=2, exp_sel_anchor=2,
    notes="Visual ip is linewise (visual_line); head sits at column 0 of the last paragraph line and the anchor stays at the initial cursor (probed Vim)", id_prefix="vis-vip")
add("visual", "52", "x foo y foo z", 0, ["v", "/", "f", "o", "o", "<CR>"], "x foo y foo z", 2,
    exp_mode="visual", live_mode=None, sel_anchor=0, exp_sel_anchor=0, id_prefix="vis-search")
add("visual", "52", "x foo y foo z", 0, ["v", "/", "f", "o", "o", "<CR>", "n"], "x foo y foo z", 8,
    exp_mode="visual", live_mode=None, sel_anchor=0, exp_sel_anchor=0,
    notes="LazyVim visual n: always forward after / search", id_prefix="vis-search-n")

# =========================================================================
# Search: /, ?, n, N, *, smartcase, LazyVim direction rule (needs #52).
# Will's config: ignorecase+smartcase; nnoremap n/N always forward/backward
# regardless of the original search direction (v:searchforward expr maps).
# =========================================================================
import re as _re


def _ci_for(pat):
    return pat == pat.lower()


def _find_all(t, pat, ci):
    return [m.start() for m in _re.finditer(_re.escape(pat), t, _re.IGNORECASE if ci else 0)]


def _search(t, pos, pat, forward, ci=None):
    if ci is None:
        ci = _ci_for(pat)
    ms = _find_all(t, pat, ci)
    if forward:
        nxt = [m for m in ms if m > pos]
        return nxt[0] if nxt else (ms[0] if ms else pos)
    prv = [m for m in ms if m < pos]
    return prv[-1] if prv else (ms[-1] if ms else pos)


BS1 = "start Foo middle foo FOO end foo"
for (pat, ci, note) in (("foo", True, "smartcase: all-lowercase pattern is case-insensitive"),
                        ("Foo", False, "smartcase: any uppercase makes it case-sensitive"),
                        ("FOO", False, "smartcase: any uppercase makes it case-sensitive")):
    exp = _search(BS1, 0, pat, True, ci)
    add("search", "52", BS1, 0, ["/"] + list(pat) + ["<CR>"], BS1, exp, live_mode=None,
        notes=note, id_prefix="search-slash")
add("search", "52", BS1, 6, ["/", "f", "o", "o", "<CR>"], BS1, _search(BS1, 6, "foo", True),
    live_mode=None, notes="match at cursor is excluded; next occurrence wins", id_prefix="search-atcursor")
add("search", "52", BS1, 0, ["/", "\\", "c", "F", "O", "O", "<CR>"], BS1,
    _find_all(BS1, "FOO", True)[0], live_mode=None, notes=r"\c forces case-insensitive", id_prefix="search-force-ci")
add("search", "52", BS1, 0, ["/", "\\", "C", "f", "o", "o", "<CR>"], BS1,
    _find_all(BS1, "foo", False)[0], live_mode=None, notes=r"\C forces case-sensitive", id_prefix="search-force-cs")
_e1 = _search(BS1, 0, "foo", True)
add("search", "52", BS1, 0, ["/", "f", "o", "o", "<CR>", "n"], BS1, _search(BS1, _e1, "foo", True),
    live_mode=None, id_prefix="search-n")
add("search", "52", BS1, 0, ["/", "f", "o", "o", "<CR>", "n", "n"], BS1,
    _search(BS1, _search(BS1, _e1, "foo", True), "foo", True), live_mode=None, id_prefix="search-nn")
_e2 = _search(BS1, 29, "foo", False)
add("search", "52", BS1, 29, ["?", "f", "o", "o", "<CR>"], BS1, _e2, live_mode=None, id_prefix="search-question")
add("search", "52", BS1, 29, ["?", "f", "o", "o", "<CR>", "n"], BS1, _search(BS1, _e2, "foo", True),
    live_mode=None, notes="LazyVim rule: n always searches forward, even after ?", id_prefix="search-lazy-n")
add("search", "52", BS1, 29, ["?", "f", "o", "o", "<CR>", "N"], BS1, _search(BS1, _e2, "foo", False),
    live_mode=None, notes="LazyVim rule: N always searches backward, even after ?", id_prefix="search-lazy-N")
add("search", "52", BS1, 0, ["/", "f", "o", "o", "<CR>", "N"], BS1, _search(BS1, _e1, "foo", False),
    live_mode=None, notes="N after / wraps to the last match (wrapscan)", id_prefix="search-lazy-N2")
add("search", "52", BS1, 0, ["/", "f", "o", "o", "<CR>", "2", "n"], BS1,
    _search(BS1, _search(BS1, _e1, "foo", True), "foo", True), live_mode=None, id_prefix="search-2n")
add("search", "52", BS1, 29, ["/", "f", "o", "o", "<CR>"], BS1, _find_all(BS1, "foo", True)[0],
    live_mode=None, notes="wrapscan wraps to the first match", id_prefix="search-wrap")
add("search", "52", BS1, 0, ["/", "z", "z", "z", "<CR>"], BS1, 0,
    live_mode=None, notes="no match: cursor unchanged (error beep)", id_prefix="search-nomatch")
add("search", "52", BS1, 0, ["/", "f", "o", "o", "<CR>", "/", "<CR>"], BS1, _search(BS1, _e1, "foo", True),
    live_mode=None, notes="empty pattern repeats the last search", id_prefix="search-repeat-empty")
BS2 = "aa foo bb foo cc"
p_foo1, p_foo2 = BS2.index("foo"), BS2.index("foo", 4)
add("search", "52", BS2, p_foo1, ["*"], BS2, p_foo2, live_mode=None,
    notes="* searches the whole word under the cursor forward", id_prefix="search-star")
add("search", "52", BS2, p_foo2, ["#"], BS2, p_foo1, live_mode=None,
    notes="# searches the whole word under the cursor backward", id_prefix="search-hash")
add("search", "52", BS2, p_foo1 + 1, ["*"], BS2, p_foo2, live_mode=None,
    notes="* from mid-word still finds the next whole word", id_prefix="search-star-mid")
BS3 = "cat bat rat dog"
add("search", "52", BS3, 0, ["/", "b", ".", "t", "<CR>"], BS3, BS3.index("bat"), live_mode=None,
    notes="regex: . matches any char", id_prefix="search-regex-dot")
add("search", "52", BS3, 0, ["/", "r", "\\", "w", "\\", "+", "<CR>"], BS3, BS3.index("rat"), live_mode=None,
    notes=r"regex: \w\+ one-or-more word chars (magic + needs escaping)", id_prefix="search-regex-w")
BS4 = "foo bar\nbar foo\nfoo"
add("search", "52", BS4, 0, ["/", "f", "o", "o", "$", "<CR>"], BS4, BS4.rindex("foo\n"), live_mode=None,
    notes="regex: $ anchors to end of line", id_prefix="search-regex-anchor")
add("search", "52", BS1, 29, ["v", "?", "f", "o", "o", "<CR>"], BS1, _e2, exp_mode="visual", live_mode=None,
    sel_anchor=29, exp_sel_anchor=29, notes="visual ? extends selection backward", id_prefix="search-vis-q")
add("search", "52", BS1, 29, ["v", "?", "f", "o", "o", "<CR>", "n"], BS1, 29, exp_mode="visual", live_mode=None,
    sel_anchor=29, exp_sel_anchor=29, notes="LazyVim visual n goes forward after ?", id_prefix="search-vis-n")
_rng = (_e2, _search(BS1, _e2, "foo", True))
add("search", "52", BS1, 29, ["?", "f", "o", "o", "<CR>", "d", "n"], BS1[:_rng[0]] + BS1[_rng[1]:], _rng[0],
    live_mode=None, notes="LazyVim operator-pending n: dn deletes forward to next match after ?", id_prefix="search-dn")
_m1 = _search(BS1, 0, "foo", True)
add("search", "52", BS1, 0, ["/", "f", "o", "o", "<CR>", "g", "n"], BS1, _m1 + 2, exp_mode="visual", live_mode=None,
    sel_anchor=0, exp_sel_anchor=_m1,
    notes="gn selects the match at/after the cursor using the last search pattern (smartcase-insensitive)", id_prefix="search-gn")
_m2 = _search(BS1, _m1, "foo", True)
add("search", "52", BS1, 0, ["/", "f", "o", "o", "<CR>", "g", "n", "g", "n"], BS1, _m2 + 2, exp_mode="visual", live_mode=None,
    sel_anchor=0, exp_sel_anchor=_m1,
    notes="in Visual mode gn extends the selection through the end of the following match; anchor stays at the first match start (probed Vim)", id_prefix="search-gn2")
# Ex commands with buffer effects (needs #52).
add("search", "52", "foo bar foo\nfoo baz", 0, [":", "s", "/", "b", "a", "r", "/", "B", "A", "R", "/", "<CR>"],
    "foo BAR foo\nfoo baz", 0, live_mode=None,
    notes=":s/// acts on the current line; cursor goes to first nonblank of the changed line (probed Vim)", id_prefix="ex-sub")
add("search", "52", "foo bar foo\nfoo baz", 0, [":", "s", "/", "f", "o", "o", "/", "x", "/", "g", "<CR>"],
    "x bar x\nfoo baz", 0, live_mode=None,
    notes=":s///g replaces all on the line; cursor goes to first nonblank of the changed line (probed Vim)", id_prefix="ex-subg")
_nt = "x bar\nx baz foo"
add("search", "52", "foo bar\nfoo baz foo", 0, [":", "%", "s", "/", "f", "o", "o", "/", "x", "/", "<CR>"],
    _nt, fnb_cursor(_nt, 1), live_mode=None,
    notes=":%s/// first match per line in range; cursor goes to first nonblank of the last changed line (probed Vim)", id_prefix="ex-suball")
add("search", "52", "one\ntwo\nthree", 0, [":", "3", "<CR>"], "one\ntwo\nthree", fnb_cursor("one\ntwo\nthree", 2),
    live_mode=None, notes=":3 goes to line 3 (verify first-nonblank column)", id_prefix="ex-line")
add("search", "52", "one\ntwo\nthree", 5, [":", "n", "o", "h", "<CR>"], "one\ntwo\nthree", 5,
    live_mode=None, notes=":noh clears highlight only", id_prefix="ex-noh")
add("search", "52", "one\ntwo", 2, [":", "w", "<CR>"], "one\ntwo", 2,
    live_mode=None, notes=":w writes the file (side effect out of corpus scope); buffer unchanged", id_prefix="ex-write")

# =========================================================================
# Insert mode entry + typing (needs #51), replace mode, <CR> splits.
# =========================================================================
def _ins_case(t, pos, keys, nt, cur, prefix, notes=None, needs="51", cat="insert"):
    add(cat, needs, t, pos, keys, nt, cur, exp_mode="normal" if keys and keys[-1] == "<Esc>" else "insert",
        live_mode=None, notes=notes, id_prefix=prefix)


_ins_case("hello world", 6, ["i", "X", "X", "<Esc>"], "hello XXworld", 7, "ins-i")
_ins_case("hello world", 6, ["a", "X", "X", "<Esc>"], "hello wXXorld", 8, "ins-a")
_ins_case("    code here", 10, ["I", "X", "X", "<Esc>"], "    XXcode here", 5, "ins-I")
_ins_case("hello world", 0, ["A", "X", "X", "<Esc>"], "hello worldXX", 12, "ins-A")
_ins_case("one\ntwo", 0, ["o", "X", "X", "<Esc>"], "one\nXX\ntwo", 5, "ins-o")
_ins_case("one\ntwo", 4, ["O", "X", "X", "<Esc>"], "one\nXX\ntwo", 5, "ins-O")
_ins_case("if x:\n    pass", 9, ["o", "y", "<Esc>"], "if x:\n    pass\n    y", 19, "ins-o-indent",
          notes="o copies the current line's indent: plain statement line, and the corpus harness sets no filename/language, so the #595 editor-style opener indent for detected languages does not apply")
_ins_case("hello world", 6, ["i", "<Esc>"], "hello world", 5, "ins-i-empty",
          notes="<Esc> steps the cursor back one even with no typing (probed against Vim 9.1)")
_ins_case("hello world", 6, ["i", "y", "o", "u", "<CR>", "n", "o", "w", "<Esc>"], "hello you\nnowworld", 12, "ins-cr")
_ins_case("hello", 1, ["R", "X", "Y", "<Esc>"], "hXYlo", 2, "ins-R")
_ins_case("ab", 1, ["R", "X", "Y", "Z", "<Esc>"], "aXYZ", 3, "ins-R-eol",
          notes="typing past EOL in Replace appends")
_ins_case("hello", 2, ["R", "<Esc>"], "hello", 1, "ins-R-empty",
          notes="<Esc> steps the cursor back one even with no typing (probed against Vim 9.1)")
_ins_case("abcd", 2, ["i", "<CR>"], "ab\ncd", 3, "ins-split")
_ins_case("hello world", 6, ["c", "w", "b", "y", "e"], "hello bye", 9, "ins-cw-type",
          notes="change operator + typed replacement, still in Insert")


# =========================================================================
# Surround: ys/cs/ds/S + gsa/gsd/gsr aliases (needs #98).
# Cursor-placement expectations are the vim-surround convention (cursor at
# the start of the acted-on text); buffer text is the firm part. Notes flag
# every case whose cursor rule should be re-checked in #98.
# =========================================================================
SB = "say hello there friend"
add("surround", None, SB, 4, ["y", "s", "i", "w", '"'], 'say "hello" there friend', 5,
    live_mode=None, notes="verify cursor placement after ys in #98", id_prefix="surround-yiw")
add("surround", None, SB, 4, ["y", "s", "i", "w", "'"], "say 'hello' there friend", 5,
    live_mode=None, id_prefix="surround-yiw")
add("surround", None, SB, 4, ["y", "s", "i", "w", ")"], "say (hello) there friend", 5,
    live_mode=None, id_prefix="surround-yiw")
add("surround", None, SB, 4, ["y", "s", "i", "w", "("], "say ( hello ) there friend", 6,
    live_mode=None, notes="opening-bracket target pads with spaces (vim-surround rule)", id_prefix="surround-yiw")
add("surround", None, SB, 4, ["y", "s", "2", "w", '"'], 'say "hello there" friend', 5,
    live_mode=None, id_prefix="surround-y2w")
add("surround", None, SB, 4, ["y", "s", "a", "w", '"'], 'say "hello "there friend', 5,
    live_mode=None, notes="aw includes the trailing space inside the quotes", id_prefix="surround-yaw")
add("surround", None, SB, 4, ["2", "y", "s", "w", '"'], 'say "hello there" friend', 5,
    live_mode=None, id_prefix="surround-y-count")
add("surround", None, SB, 0, ["y", "s", "s", '"'], '"say hello there friend"', 1,
    live_mode=None, id_prefix="surround-yss")
TQ = 'say "hello" there'
add("surround", None, TQ, 5, ["d", "s", '"'], "say hello there", 4, live_mode=None, id_prefix="surround-ds")
add("surround", None, TQ, 5, ["c", "s", '"', "'"], "say 'hello' there", 5, live_mode=None, id_prefix="surround-cs")
add("surround", None, TQ, 5, ["c", "s", '"', ")"], "say (hello) there", 5, live_mode=None, id_prefix="surround-cs")
add("surround", None, TQ, 5, ["c", "s", '"', "("], "say ( hello ) there", 6,
    live_mode=None, notes="change to opening bracket pads with spaces", id_prefix="surround-cs")
TSQ = "say 'hello' there"
add("surround", None, TSQ, 5, ["d", "s", "'"], "say hello there", 4, live_mode=None, id_prefix="surround-ds")
add("surround", None, TSQ, 5, ["c", "s", "'", "("], "say ( hello ) there", 6, live_mode=None, id_prefix="surround-cs")
TB2 = "f(a, (b, c), d)"
add("surround", None, TB2, 6, ["d", "s", "("], "f(a, b, c, d)", 5, live_mode=None,
    notes="ds( removes the innermost enclosing pair; cursor tracks its character (shifted left by the removed '(')",
    id_prefix="surround-ds-inner")
add("surround", None, TB2, 2, ["d", "s", ")"], "fa, (b, c), d", 1, live_mode=None,
    notes="ds) from inside nested parens removes the enclosing pair; cursor tracks its character (shifted left by the removed '(')",
    id_prefix="surround-ds-outer")
add("surround", None, "say hello there", 4, ["v", "l", "l", "S", '"'], 'say "hel"lo there', 5,
    exp_mode="normal", live_mode=None, sel_anchor=4, notes="visual S wraps the selection", id_prefix="surround-visS")
add("surround", None, "one\ntwo", 0, ["V", "j", "S", '"'], '"one"\n"two"', 0,
    exp_mode="normal", live_mode=None, sel_anchor=0,
    notes="visual-line S surrounds each affected line (V then j selects both lines)",
    id_prefix="surround-vislineS")
add("surround", None, SB, 4, ["g", "s", "a", "i", "w", '"'], 'say "hello" there friend', 5,
    live_mode=None, notes="gsa alias == ys (Will's config)", id_prefix="surround-gsa")
add("surround", None, TQ, 5, ["g", "s", "d", '"'], "say hello there", 4,
    live_mode=None, notes="gsd alias == ds (Will's config)", id_prefix="surround-gsd")
add("surround", None, TQ, 5, ["g", "s", "r", '"', ")"], "say (hello) there", 5,
    live_mode=None, notes="gsr alias == cs (Will's config)", id_prefix="surround-gsr")
add("surround", None, "say hello there", 4, ["v", "l", "l", "g", "s", "a", '"'], 'say "hel"lo there', 5,
    exp_mode="normal", live_mode=None, sel_anchor=4, notes="visual gsa alias == visual S", id_prefix="surround-visgsa")
TM2 = "if (x) {\n  doThing();\n}"
_o, _c = TM2.index("{"), TM2.index("}")
add("surround", None, TM2, TM2.index("doThing") + 2, ["d", "s", "{"],
    TM2[:_o] + TM2[_o + 1:_c] + TM2[_c + 1:], TM2.index("doThing") + 1, live_mode=None,
    notes="multiline ds{: cursor tracks its character, shifted by the removed '{'",
    id_prefix="surround-ds-brace")
add("surround", None, 'say "hello" there\nsay "hi" there', 5, ["d", "s", '"', "j", "."],
    "say hello there\nsay hi there", 20, live_mode=None,
    notes="dot-repeat replays ds on the next line; cursor tracks its character",
    id_prefix="surround-dot")

# =========================================================================
# Commentary: gcc / gc{motion} / visual gc (needs #98).
# Assumption (README): commentstring is "// %s" for corpus buffers.
# =========================================================================
CB = "int x = 1;\nint y = 2;\nint z = 3;"
_l1 = CB.index("int y")
add("commentary", None, CB, 0, ["g", "c", "c"], "// int x = 1;\nint y = 2;\nint z = 3;", 0,
    live_mode=None, id_prefix="comment-gcc")
add("commentary", None, CB, _l1 + 4, ["g", "c", "c"],
    "int x = 1;\n// int y = 2;\nint z = 3;", _l1 + 7, live_mode=None,
    notes="cursor keeps its column relative to the code", id_prefix="comment-gcc-mid")
CC1 = "// int x = 1;\nint y = 2;"
add("commentary", None, CC1, 5, ["g", "c", "c"], "int x = 1;\nint y = 2;", 2,
    live_mode=None, notes="gcc toggles: commented line is uncommented", id_prefix="comment-uncomment")
add("commentary", None, CB, 0, ["2", "g", "c", "c"], "// int x = 1;\n// int y = 2;\nint z = 3;", 0,
    live_mode=None, id_prefix="comment-2gcc")
add("commentary", None, CB, _l1, ["3", "g", "c", "c"],
    "int x = 1;\n// int y = 2;\n// int z = 3;", _l1, live_mode=None,
    notes="counted gcc comments count lines starting at the cursor line (like 3dd, probed on Vim 9.1): lines 2-3; cursor at the insertion point stays",
    id_prefix="comment-3gcc")
add("commentary", None, CB, 0, ["g", "c", "j"], "// int x = 1;\n// int y = 2;\nint z = 3;", 0,
    live_mode=None, id_prefix="comment-gcj")
add("commentary", None, CB, _l1 + 2, ["g", "c", "k"], "// int x = 1;\n// int y = 2;\nint z = 3;", _l1 + 8,
    live_mode=None,
    notes="cursor keeps its column relative to the code (the 't' at line-2 col 2 lands at new line-2 start + col 5)",
    id_prefix="comment-gck")
add("commentary", None, CB, 4, ["g", "c", "w"], "// int x = 1;\nint y = 2;\nint z = 3;", 7,
    live_mode=None, notes="gcw toggles the line(s) the motion touches", id_prefix="comment-gcw")
add("commentary", None, CB, 0, ["V", "j", "g", "c"], "// int x = 1;\n// int y = 2;\nint z = 3;", 0,
    exp_mode="normal", live_mode=None, sel_anchor=0, id_prefix="comment-vis")
CE = "int x;\n\nint y;"
add("commentary", None, CE, 7, ["g", "c", "c"], CE, 7, live_mode=None,
    notes="verify: gcc on an empty line is a no-op", id_prefix="comment-empty")
add("commentary", None, "//int x;", 4, ["g", "c", "c"], "int x;", 2, live_mode=None,
    notes="uncomment removes only the commentstring marker", id_prefix="comment-nospace")
add("commentary", None, CB, 0, ["g", "c", "c", "j", "."], "// int x = 1;\n// int y = 2;\nint z = 3;", 14,
    live_mode=None,
    notes="dot-repeat replays gcc on the next line; cursor at the insertion point stays",
    id_prefix="comment-dot")
add("commentary", None, CB, _l1 + 4, ["g", "c", "i", "w"], "int x = 1;\n// int y = 2;\nint z = 3;", _l1 + 7,
    live_mode=None, notes="gc with a text object toggles the line(s) it spans",
    id_prefix="comment-gciw")

# =========================================================================
# mini-ai: iq/aq any-quote, ib/ab any-bracket (needs #98).
# =========================================================================
MQ = "x = \"hello\" + 'world' end"
_ph = MQ.index("hello") + 1
_pw = MQ.index("world") + 1
_sr, _er = any_quote_range(MQ, _ph, False)
add("mini-ai", None, MQ, _ph, ["d", "i", "q"], MQ[:_sr] + MQ[_er:], _sr, live_mode=None,
    registers={'"': MQ[_sr:_er]}, id_prefix="miniai-diq")
_sr, _er = any_quote_range(MQ, _ph, False)
add("mini-ai", None, MQ, _ph, ["c", "i", "q"], MQ[:_sr] + MQ[_er:], _sr, exp_mode="insert",
    live_mode=None, registers={'"': MQ[_sr:_er]}, id_prefix="miniai-ciq")
_sr, _er = any_quote_range(MQ, _ph, True)
add("mini-ai", None, MQ, _ph, ["y", "a", "q"], MQ, _sr, live_mode=None,
    registers={'"': MQ[_sr:_er], "0": MQ[_sr:_er]},
    notes="yank leaves the cursor at the start of the yanked region (Vim change.txt; probed yiw/yi\" on Vim 9.1)",
    id_prefix="miniai-yaq")
_sr, _er = any_quote_range(MQ, _pw, True)
add("mini-ai", None, MQ, _pw, ["d", "a", "q"], MQ[:_sr] + MQ[_er:], _sr, live_mode=None,
    registers={'"': MQ[_sr:_er]}, notes="aq picks the single-quote pair around the cursor", id_prefix="miniai-daq")
_pplus = MQ.index("+")
_sr, _er = any_quote_range(MQ, _pplus, False)
add("mini-ai", None, MQ, _pplus, ["d", "i", "q"], MQ[:_sr] + MQ[_er:], _sr, live_mode=None,
    notes="verify: iq between pairs picks the nearest forward pair (mini-ai any-quote)", id_prefix="miniai-between")
MB = "run `make build` now"
_pb = MB.index("make") + 1
_sr, _er = any_quote_range(MB, _pb, False)
add("mini-ai", None, MB, _pb, ["d", "i", "q"], MB[:_sr] + MB[_er:], _sr, live_mode=None,
    registers={'"': MB[_sr:_er]}, notes="backtick is a mini-ai quote character", id_prefix="miniai-backtick")
_sr, _er = any_bracket_range(TB2, 6, False)
add("mini-ai", None, TB2, 6, ["d", "i", "b"], TB2[:_sr] + TB2[_er:], _sr, live_mode=None,
    registers={'"': TB2[_sr:_er]}, notes="ib picks the innermost bracket pair of any type", id_prefix="miniai-dib")
_sr, _er = any_bracket_range(TB2, 6, True)
add("mini-ai", None, TB2, 6, ["d", "a", "b"], TB2[:_sr] + TB2[_er:], _sr, live_mode=None,
    registers={'"': TB2[_sr:_er]}, id_prefix="miniai-dab")
_sr, _er = any_bracket_range(TB2, 2, False)
add("mini-ai", None, TB2, 2, ["d", "i", "b"], TB2[:_sr] + TB2[_er:], _sr, live_mode=None,
    registers={'"': TB2[_sr:_er]}, notes="ib on an outer-only position picks the outer pair", id_prefix="miniai-dib-outer")
BD = "cfg = {key: [1, 2], other: 3}"
_p2 = BD.index("2")
_sr, _er = any_bracket_range(BD, _p2, False)
add("mini-ai", None, BD, _p2, ["d", "i", "b"], BD[:_sr] + BD[_er:], _sr, live_mode=None,
    registers={'"': BD[_sr:_er]}, notes="ib prefers the [] pair over the enclosing {} pair", id_prefix="miniai-dib-dict")
_sr, _er = any_bracket_range(BD, BD.index("key") + 1, True)
add("mini-ai", None, BD, BD.index("key") + 1, ["y", "a", "b"], BD, _sr, live_mode=None,
    registers={'"': BD[_sr:_er], "0": BD[_sr:_er]},
    notes="yank leaves the cursor at the start of the yanked region (see miniai-yaq)",
    id_prefix="miniai-yab")
_sr, _er = any_quote_range(MQ, _ph, False)
add("mini-ai", None, MQ, _ph, ["y", "i", "q"], MQ, _sr, live_mode=None,
    registers={'"': MQ[_sr:_er], "0": MQ[_sr:_er]},
    notes="yank leaves the cursor at the start of the yanked region (see miniai-yaq)",
    id_prefix="miniai-yiq")
_sr, _er = any_quote_range(MQ, _ph, False)
add("mini-ai", None, MQ, _ph, ["v", "i", "q"], MQ, _er - 1, exp_mode="visual",
    live_mode=None, exp_sel_anchor=_sr,
    notes="visual iq selects the inner quote text without an operator",
    id_prefix="miniai-viq")

# =========================================================================
# argtextobj: ia/aa argument objects (needs #98).
# =========================================================================
AB = "result = compute(alpha, beta, gamma)"
_pa, _pb2, _pg = AB.index("alpha") + 1, AB.index("beta") + 1, AB.index("gamma") + 1
_sr, _er = arg_range(AB, _pb2, False)
add("argtextobj", None, AB, _pb2, ["c", "i", "a"], AB[:_sr] + AB[_er:], _sr, exp_mode="insert",
    live_mode=None, registers={'"': AB[_sr:_er]}, id_prefix="arg-cia")
add("argtextobj", None, AB, _pb2, ["d", "i", "a"], AB[:_sr] + AB[_er:], _sr, live_mode=None,
    registers={'"': AB[_sr:_er]}, id_prefix="arg-dia")
_sr, _er = arg_range(AB, _pb2, True)
add("argtextobj", None, AB, _pb2, ["d", "a", "a"], AB[:_sr] + AB[_er:], _sr, live_mode=None,
    registers={'"': AB[_sr:_er]}, notes="aa on a middle arg takes the following separator", id_prefix="arg-daa-mid")
_sr, _er = arg_range(AB, _pa, True)
add("argtextobj", None, AB, _pa, ["d", "a", "a"], AB[:_sr] + AB[_er:], _sr, live_mode=None,
    registers={'"': AB[_sr:_er]}, id_prefix="arg-daa-first")
_sr, _er = arg_range(AB, _pg, True)
add("argtextobj", None, AB, _pg, ["d", "a", "a"], AB[:_sr] + AB[_er:], _sr, live_mode=None,
    registers={'"': AB[_sr:_er]}, notes="aa on the last arg takes the preceding separator", id_prefix="arg-daa-last")
_sr, _er = arg_range(AB, _pb2, False)
add("argtextobj", None, AB, _pb2, ["y", "i", "a"], AB, _sr, live_mode=None,
    registers={'"': AB[_sr:_er], "0": AB[_sr:_er]},
    notes="yank leaves the cursor at the start of the yanked region (Vim change.txt; probed yiw/yi\" on Vim 9.1)",
    id_prefix="arg-yia")
AB2 = "outer(inner(x, y), z)"
_py = AB2.index("y")
_sr, _er = arg_range(AB2, _py, False)
add("argtextobj", None, AB2, _py, ["d", "i", "a"], AB2[:_sr] + AB2[_er:], _sr, live_mode=None,
    registers={'"': AB2[_sr:_er]}, notes="ia selects the innermost call's argument", id_prefix="arg-dia-nested")
AB3 = "vals = [one, two, three]"
_pt = AB3.index("two") + 1
_sr, _er = arg_range(AB3, _pt, False)
add("argtextobj", None, AB3, _pt, ["c", "i", "a"], AB3[:_sr] + AB3[_er:], _sr, exp_mode="insert",
    live_mode=None, registers={'"': AB3[_sr:_er]}, id_prefix="arg-cia-list")
AB4 = "point = {x: 10, y: 20}"
_px = AB4.index("x:") + 2
_sr, _er = arg_range(AB4, _px, False)
add("argtextobj", None, AB4, _px, ["d", "i", "a"], AB4[:_sr] + AB4[_er:], _sr, live_mode=None,
    registers={'"': AB4[_sr:_er]}, notes="verify: argtextobj treats {} contents as arguments", id_prefix="arg-dia-brace")
AB5 = 'log("value, with comma", other)'
_po = AB5.index("other") + 1
_sr, _er = arg_range(AB5, _po, False)
add("argtextobj", None, AB5, _po, ["d", "i", "a"], AB5[:_sr] + AB5[_er:], _sr, live_mode=None,
    registers={'"': AB5[_sr:_er]},
    notes="verify: commas inside quotes must not split arguments (implementation must be quote-aware)", id_prefix="arg-dia-quote")
AB6 = "f(alpha)"
_p6 = AB6.index("alpha") + 1
_sr, _er = arg_range(AB6, _p6, True)
add("argtextobj", None, AB6, _p6, ["d", "a", "a"], AB6[:_sr] + AB6[_er:], _sr, live_mode=None,
    registers={'"': AB6[_sr:_er]},
    notes="aa on a sole argument takes just the argument (no separator exists)",
    id_prefix="arg-daa-single")
_sr, _er = arg_range(AB, _pb2, False)
add("argtextobj", None, AB, _pb2, ["v", "i", "a"], AB, _er - 1, exp_mode="visual",
    live_mode=None, exp_sel_anchor=_sr,
    notes="visual ia selects the current argument without an operator",
    id_prefix="arg-via")

# =========================================================================
# Will-config mapping layer (needs #21): jj escape, <Space> Nop, expr maps.
# (LazyVim n/N direction cases live in `search`, gated on #52.)
# =========================================================================
add("config", "21", "ab", 1, ["a", "j", "j"], "ab", 1, exp_mode="normal", live_mode=None,
    notes="inoremap jj <Esc>: the jj pair is consumed as Escape, nothing inserted", id_prefix="config-jj")
add("config", "21", "xy", 0, ["i", "h", "i", "j", "j"], "hixy", 1, exp_mode="normal", live_mode=None,
    notes="typed text before jj stays; jj itself inserts nothing", id_prefix="config-jj2")
add("config", "21", "ab", 0, ["i", "j", "x", "<Esc>"], "jxab", 1, exp_mode="normal", live_mode=None,
    notes="j followed by a non-j inserts literally", id_prefix="config-jx")
add("config", "21", "hello", 2, ["<Space>"], "hello", 2, exp_mode="normal", live_mode=None,
    notes="nnoremap <Space> <Nop> (leader alone does nothing)", id_prefix="config-space")
add("config", "21", "hello", 2, ["<Space>", "u", "r"], "hello", 2, exp_mode="normal", live_mode=None,
    notes="<leader>ur == :nohlsearch<CR><Esc>: buffer/cursor unaffected", id_prefix="config-leader-ur")
add("config", "21", "hello", 2, ["<Esc>"], "hello", 2, exp_mode="normal", live_mode=None,
    notes="nnoremap <Esc> :nohlsearch<CR><Esc>: buffer/cursor unaffected (highlight side effect out of scope)", id_prefix="config-esc")


def _scaffold_final(mode, keys):
    cur = mode
    for k in keys:
        kk = "escape" if k == "<Esc>" else k
        if kk == "escape":
            cur = "normal"
        elif cur == "normal" and kk in ("i", "a", "o", "O", "I", "A"):
            cur = "insert"
        elif cur == "normal" and kk == "v":
            cur = "visual"
        elif cur == "normal" and kk == "V":
            cur = "visual_line"
        elif cur == "normal" and kk == "R":
            cur = "replace"
    return cur


def main():
    # Recompute live_mode=None rows with the exact scaffold transition rules
    # mirrored from kestrel-vim::transition (mode-only assertion).
    for c in CASES:
        # live_mode is derived, never authored: it records exactly whether
        # kestrel_vim::transition already reproduces the final mode.
        c["live_mode"] = _scaffold_final(c["mode"], c["keys"]) == c["expect_mode"]
    ids = [c["id"] for c in CASES]
    assert len(ids) == len(set(ids)), "duplicate case ids"
    out = os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "corpus.json"))
    with open(out, "w", encoding="utf-8") as f:
        json.dump({"version": 1, "cases": CASES}, f, indent=1, ensure_ascii=False)
        f.write("\n")
    from collections import Counter
    counts = Counter(c["category"] for c in CASES)
    needs = Counter(str(c["needs"]) for c in CASES)
    live = sum(1 for c in CASES if c["needs"] is None)
    print("wrote %s: %d cases (%d live-motion, %d live-mode)" % (out, len(CASES), live,
          sum(1 for c in CASES if c["live_mode"])))
    for k in sorted(counts):
        print("  %-14s %4d" % (k, counts[k]))
    print("  needs:", dict(sorted(needs.items())))
    if len(CASES) < 500:
        print("ERROR: corpus must have >= 500 cases", file=sys.stderr)
        sys.exit(1)


if __name__ == "__main__":
    main()
