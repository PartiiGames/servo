#!/usr/bin/env python3
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at http://mozilla.org/MPL/2.0/.
"""Partii (optb, 2026-12-09): generator of WebRender's generic base set G (generator rule v2).

Runtime harness/perf/wr-optb-gate.txt, "Generator rule v2". G is the list of draw states the precompile
thread builds before a page draws (renderer/partii_precompile.rs, PARTII_WR_BASE=1). Every input is
WebRender's own code at this commit; no game, page or recording is read, and the output is never edited
(gate condition b). Steps:

  programs  WebRender's shader table (webrender_build get_shader_features, run by base-gen/), union over
            every flag combination: a superset of what Shaders::precache_all lists on any device. The
            runtime keeps the lines whose program its own precache list holds.
  where     every place the renderer binds a program (`.<accessor>().bind(`, `let shader = ...get(..);
            shader.bind(`, in renderer/mod.rs, composite.rs, upload.rs), mapped to programs through the
            accessor's Shaders fields and the field's `create_shader` / `BrushShader::new` /
            `TextShader::new` / `CompositorShaders::new` calls in shade.rs.
  blend     at each bind site: the last `set_blend(true|false` above it in the same function (else at
            each call of that function, one level up), and with blending on the last `set_blend_mode_*`
            above it. At the batch sites (`Shaders::get`) the program follows the batch's BlendMode:
            BrushShader::get_handle's arms (and the ALPHA_PASS the alpha pass ORs into the batch
            features), Shaders::get_handle's TextRun arms, and the alpha pass's BlendMode ->
            set_blend_mode_* match; of a program's possible modes the one batch.rs + quad.rs name most
            often is used.
  depth     only on targets WebRender allocates with depth: the picture-cache tile (picture_textures.rs
            `has_depth: true`), i.e. the bind sites in draw_picture_cache_target and the functions it
            calls. The state is the last depth-test and depth-write calls above the site (same
            function, else its caller). Every other target: no depth attachment, depth off.
  samplers  WebRender's data textures at the formats, filters and smallest sizes it allocates them with
            (vertex.rs, gpu_buffer.rs, renderer/mod.rs, init.rs), plus the gate's colour source on unit
            0 (RGBA8 linear, power-of-two and not) and clip mask on unit 8 (R8 linear power-of-two).

What can't be read mechanically falls back to a rule written here, and every fallback used is listed in
the output's `# fallback:` lines. `--check` regenerates and fails unless the committed file is identical.
"""

import argparse
import hashlib
import os
import re
import subprocess
import sys
from collections import Counter, OrderedDict

HERE = os.path.dirname(os.path.abspath(__file__))
WR = os.path.dirname(HERE)
SRC = os.path.join(WR, "src")
OUT = os.path.join(SRC, "device", "partii_base_set.txt")
FORMAT = 1
INPUTS = [
    "renderer/shade.rs", "renderer/mod.rs", "renderer/composite.rs", "renderer/upload.rs",
    "renderer/vertex.rs", "renderer/gpu_buffer.rs", "renderer/init.rs", "batch.rs", "quad.rs",
    "picture_textures.rs",
]
GENERATOR = ["partii/gen_base_set.py", "partii/base-gen/Cargo.toml", "partii/base-gen/Cargo.lock",
             "partii/base-gen/src/main.rs"]
BIND_FILES = ["renderer/mod.rs", "renderer/composite.rs", "renderer/upload.rs"]

FALLBACKS = []


def fallback(msg):
    if msg not in FALLBACKS:
        FALLBACKS.append(msg)


def read(rel, base=SRC):
    with open(os.path.join(base, rel), encoding="utf-8") as f:
        return f.read()


def strip_comments(text):
    # Line comments out (same length, so offsets stay); string literals are kept for names.
    return re.sub(r"//[^\n]*", lambda m: " " * len(m.group(0)), text)


def block_end(text, open_idx):
    depth = 0
    for i in range(open_idx, len(text)):
        c = text[i]
        if c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth == 0:
                return i
    raise SystemExit("unbalanced braces")


def functions(text):
    """[(name, start, end)] of every fn body (start = offset of its `{`)."""
    out = []
    for m in re.finditer(r"\bfn\s+(\w+)\s*(?:<[^{;]*?>)?\s*\(", text):
        # The body's brace: the first `{` after the signature's closing paren at depth 0.
        i = m.end()
        par = 1
        while par and i < len(text):
            if text[i] == "(":
                par += 1
            elif text[i] == ")":
                par -= 1
            i += 1
        j = i
        while j < len(text) and text[j] not in "{;":
            j += 1
        if j < len(text) and text[j] == "{":
            out.append((m.group(1), j, block_end(text, j)))
    return out


def fn_body(text, name, after=0):
    for n, s, e in functions(text):
        if n == name and s >= after:
            return text[s:e + 1]
    raise SystemExit(f"fn {name} not found")


def enclosing(funcs, pos):
    best = None
    for n, s, e in funcs:
        if s <= pos <= e and (best is None or s > best[1]):
            best = (n, s, e)
    return best


# ---------------------------------------------------------------- programs (WebRender's shader table)

def shader_table(table_file):
    if table_file:
        text = open(table_file, encoding="utf-8").read()
    else:
        manifest = os.path.join(HERE, "base-gen", "Cargo.toml")
        text = subprocess.run(["cargo", "run", "--quiet", "--locked", "--manifest-path", manifest],
                              check=True, capture_output=True, text=True).stdout
    programs, mvtw = [], None
    for line in text.splitlines():
        name, _, feats = line.partition("\t")
        if name == "MAX_VERTEX_TEXTURE_WIDTH":
            mvtw = int(feats)
            continue
        fs = tuple(sorted(f for f in feats.split(",") if f))
        programs.append((name, fs))
    if mvtw is None or not programs:
        raise SystemExit("base-gen output incomplete")
    return programs, mvtw


def full_name(name, fs):
    return name if not fs else name + "_" + "_".join(fs)


# ---------------------------------------------------------------- shade.rs: fields, accessors, handles

def consts(shade):
    return dict(re.findall(r'const (\w+): &str = "(\w+)";', shade))


def feature_expr(expr, cs, vecs):
    """A feature list expression -> frozenset, or None when it isn't a literal list."""
    e = expr.strip()
    m = re.fullmatch(r"&(\w+)", e)
    if m and m.group(1) in vecs:
        e = "&[" + vecs[m.group(1)] + "]"
    m = re.fullmatch(r"&\[(.*)\]", e, re.S)
    if not m:
        return None
    out = []
    for item in [x.strip() for x in m.group(1).split(",") if x.strip()]:
        if re.fullmatch(r'"(\w+)"', item):
            out.append(item.strip('"'))
        elif item in cs:
            out.append(cs[item])
        else:
            return None
    return frozenset(out)


def shaders_fields(shade):
    """Shaders field -> (kind, base name, base features or None for 'every variant of the name')."""
    cs = consts(shade)
    new = fn_body(shade, "new", shade.index("impl Shaders {"))
    vecs = {m.group(1): m.group(2) for m in re.finditer(r"let (?:mut )?(\w+) = vec!\[([^\]]*)\];", new)}
    ctor = r'(loader\.create_shader\(\s*ShaderKind::[\w:()]+,|BrushShader::new\(|TextShader::new\()\s*"(\w+)",(.*?),\s*&(?:mut )?(?:shader_list)'
    fields, locals_ = {}, {}

    def kind_of(c):
        return "brush" if c.startswith("Brush") else "text" if c.startswith("Text") else "plain"

    # `let x = <ctor>` (possibly inside `if .. { Some(<ctor>) }`), up to the next statement at the same indentation.
    for m in re.finditer(r"\n(\s+)let (?:mut )?(\w+) = ", new):
        indent, var = m.group(1), m.group(2)
        end = new.find("\n" + indent + "let ", m.end())
        chunk = new[m.end(): end if end >= 0 else len(new)]
        c = re.search(ctor, chunk, re.S)
        if c and chunk.lstrip().startswith(("loader", "BrushShader", "TextShader", "if ", "Some(")):
            locals_[var] = (kind_of(c.group(1)), c.group(2), feature_expr(c.group(3), cs, vecs))
        if var == "composite" and "CompositorShaders::new" in chunk:
            locals_[var] = ("plain", "composite", None)
    for var, v in locals_.items():
        fields[var] = v
    # Vec fields filled in loops: `field[i] = Some(<ctor>)` or `field[i] = Some(local)`.
    for m in re.finditer(r"(\w+)\[[^\]]+\]\s*=\s*Some\(", new):
        field, rest = m.group(1), new[m.end():]
        c = re.match(r"\s*" + ctor, rest, re.S)
        if c:
            fields[field] = (kind_of(c.group(1)), c.group(2), None)
            continue
        loc = re.match(r"\s*(\w+)\)", rest)
        if loc and loc.group(1) in locals_:
            k, n, _ = locals_[loc.group(1)]
            fields[field] = (k, n, None)
    return fields


def handle_features(shade, struct):
    """BrushShader/TextShader handle -> features its `new` adds (a feature-list var named <handle>_features)."""
    cs = consts(shade)
    new = fn_body(shade, "new", shade.index("impl " + struct + " {"))
    base = {}
    # In source order: a list copied from another (`x_features = y_features.to_vec()`) takes y's pushes so far.
    for m in re.finditer(r"let (?:mut )?(\w+)_features = (\w+)\.to_vec\(\);|(\w+)_features\.push\((\w+|\"\w+\")\);", new):
        if m.group(1):
            src = m.group(2)
            base[m.group(1)] = set() if src == "features" else set(base.get(src[: -len("_features")], set()))
        else:
            v = m.group(4)
            base.setdefault(m.group(3), set()).add(v.strip('"') if v.startswith('"') else cs.get(v, v))
    # Handles: `let <h> = ...create_shader(.., &<v>_features` / `Some(shader)` blocks.
    handles = {}
    for m in re.finditer(r"let (\w+) = (?:if [^{]*\{\s*(?:let (?:mut )?\w+_features = [^;]*;\s*(?:\w+_features\.push\([^;]*\);\s*)*)?let shader = )?loader\.create_shader\([^;]*?&(\w+)_features", new, re.S):
        handles[m.group(1)] = frozenset(base.get(m.group(2), set()))
    return handles


def owner(fs, cands):
    """The candidate whose feature set is the largest subset of fs."""
    best = None
    for key, f in cands.items():
        if f <= set(fs) and (best is None or len(f) > len(cands[best])):
            best = key
    return best


def match_arms(body):
    """[(patterns text, arm body)] of the first `match` in body."""
    m = re.search(r"match [^{]*\{", body)
    end = block_end(body, m.end() - 1)
    inner = body[m.end(): end]
    arms, i, depth, start = [], 0, 0, 0
    # Split at `=>` / arm ends at depth 0.
    parts = re.split(r"=>", inner)
    pats = [parts[0]]
    bodies = []
    for p in parts[1:]:
        # The arm body ends at the first `,` or `}` that closes it at depth 0; the rest is the next pattern.
        d, k = 0, 0
        while k < len(p):
            ch = p[k]
            if ch in "{(":
                d += 1
            elif ch in "})":
                d -= 1
                if d == 0 and ch == "}" and p[:k + 1].strip().startswith("{"):
                    k += 1
                    break
            elif ch == "," and d == 0:
                break
            k += 1
        bodies.append(p[:k])
        pats.append(p[k:].lstrip(",").strip())
    for pat, b in zip(pats, bodies):
        arms.append((pat.strip(), b))
    return arms


def blend_variants(mod):
    m = re.search(r"pub enum BlendMode \{(.*?)\}", mod, re.S)
    return [re.match(r"\w+", v.strip()).group(0) for v in m.group(1).split(",") if v.strip()]


def brush_handle_modes(shade, variants):
    """BrushShader handle -> [(mode or '*', needs ALPHA_PASS batch feature: True/False/None)]."""
    body = fn_body(shade, "get_handle", shade.index("impl BrushShader {"))
    out = {}
    for pat, arm in match_arms(body):
        modes = ["*"] if pat.startswith("_ if") else [x for x in re.findall(r"BlendMode::(\w+)", pat)]
        cond = re.search(r"if features\.contains\(BatchFeatures::ALPHA_PASS\)\s*\{\s*self\.(\w+)\s*\}\s*else\s*\{\s*self\.(\w+)", arm)
        if cond:
            picks = [(cond.group(1), True), (cond.group(2), False)]
        else:
            picks = [(h, None) for h in re.findall(r"self\.(\w+)", arm)]
        for h, alpha in picks:
            for mode in modes:
                out.setdefault(h, []).append((mode, alpha))
    return out


def text_field_modes(shade, variants):
    """Shaders::get_handle's TextRun arm: text field -> modes that pick it."""
    body = fn_body(shade, "get_handle", shade.index("impl Shaders {"))
    m = re.search(r"BatchKind::TextRun\(\w+\)\s*=>\s*\{", body)
    arm = body[m.end() - 1: block_end(body, m.end() - 1) + 1]
    out, named = {}, set()
    for pat, b in match_arms(arm):
        f = re.search(r"self\.(\w+)", b).group(1)
        if pat.strip() == "_":
            out[f] = None
        else:
            ms = re.findall(r"BlendMode::(\w+)", pat)
            named |= set(ms)
            out[f] = ms
    for f, ms in out.items():
        if ms is None:
            out[f] = [v for v in variants if v not in named]
    return out


def text_handles(shade):
    """TextShader handle -> features its `new` adds (pushes onto <handle>_features)."""
    new = fn_body(shade, "new", shade.index("impl TextShader {"))
    out = {}
    for m in re.finditer(r"let mut (\w+)_features = features\.to_vec\(\);", new):
        h = m.group(1)
        out[h] = frozenset(re.findall(r"\b" + h + r'_features\.push\("(\w+)"\);', new))
    return out


def text_guard_handle(shade):
    body = fn_body(shade, "get_handle", shade.index("impl TextShader {"))
    for pat, arm in match_arms(body):
        if pat.startswith("_ if"):
            return re.search(r"self\.(\w+)", arm).group(1)
    return None


def accessors(shade, fields):
    """Shaders accessor -> fields it can return."""
    impl = shade.index("impl Shaders {")
    end = block_end(shade, shade.index("{", impl))
    text = shade[impl:end]
    out = {}
    for n, s, e in functions(text):
        body = text[s:e + 1]
        refs = [f for f in re.findall(r"self\.(\w+)", body) if f in fields]
        if "self.get_handle(" in body:
            refs += [f for f in re.findall(r"self\.(\w+)", fn_body(text, "get_handle")) if f in fields]
        if refs:
            out[n] = list(OrderedDict.fromkeys(refs))
    return out


# ---------------------------------------------------------------- bind sites, blend and depth

def bind_sites(acc):
    sites = []
    for rel in BIND_FILES:
        text = strip_comments(read(rel))
        funcs = functions(text)
        for m in re.finditer(r"\.bind\(", text):
            stmt_start = max(text.rfind(";", 0, m.start()), text.rfind("{", 0, m.start()))
            stmt = text[stmt_start: m.start()]
            a = re.findall(r"\.(\w+)\s*\(", stmt)
            a = [x for x in a if x in acc]
            call = None
            if a:
                call = re.search(r"\." + a[-1] + r"\s*\(([^;]*?)\)\s*\.bind$", stmt.strip(), re.S)
            elif re.search(r"\bshader\s*$", stmt):
                f = enclosing(funcs, m.start())
                let = list(re.finditer(r"let shader = (?:\w+)\.(\w+)\(([^;]*?)\);", text[f[1]: m.start()], re.S))
                if let and let[-1].group(1) in acc:
                    a, call = [let[-1].group(1)], let[-1]
            if not a:
                continue
            args = call.group(len(call.groups())) if call else ""
            sites.append((rel, text, funcs, m.start(), a[-1], "BatchFeatures::ALPHA_PASS" in args))
    return sites


def last_call(text, start, end, pattern):
    hits = list(re.finditer(pattern, text[start:end]))
    return hits[-1] if hits else None


BLEND = r"set_blend\((true|false|\w+)\s*[,)]"
MODE = r"set_blend_mode_(\w+)\("
DTEST = r"\.(enable_depth\(DepthFunction::(\w+)\)|disable_depth\(\))"
DWRITE = r"\.(enable_depth_write|disable_depth_write)\(\)"


def scopes(text, funcs, pos):
    """Where state is read for a bind site: its own function above pos, or, when that function sets none
    of the state looked for, each call of the function (one level up) above the call."""
    f = enclosing(funcs, pos)
    calls = []
    for m in re.finditer(r"\." + f[0] + r"\(", text):
        g = enclosing(funcs, m.start())
        if g and g[0] != f[0]:
            calls.append((g[1], m.start()))
    return (f[1], pos), calls


def state_at(text, funcs, pos, pattern):
    """[(hit, scope)]: the last call matching pattern above pos in its function, else above each call."""
    own, calls = scopes(text, funcs, pos)
    hit = last_call(text, own[0], own[1], pattern)
    if hit:
        return [(hit, own)]
    out = []
    for sc in calls:
        h = last_call(text, sc[0], sc[1], pattern)
        if h:
            out.append((h, sc))
    return out


def blend_states(text, funcs, pos):
    """[(on: bool, mode or None)] in effect at pos; the mode is read in the same scope as the set_blend."""
    found = state_at(text, funcs, pos, BLEND)
    if not found:
        fallback("blend: a bind site whose function and callers never call set_blend -> off "
                 "(draw_frame and the composite pass start with set_blend(false))")
        return [(False, None)]
    res = []
    for b, sc in found:
        v = b.group(1)
        ons = [v == "true"] if v in ("true", "false") else [False, True]
        if v not in ("true", "false"):
            fallback("blend: set_blend with a non-literal argument -> both on and off")
        for on in ons:
            if not on:
                res.append((False, None))
                continue
            m = last_call(text, sc[0], sc[1], MODE)
            if not m:
                own, calls = scopes(text, funcs, pos)
                ms = [last_call(text, c[0], c[1], MODE) for c in ([own] if sc != own else calls)]
                ms = [x for x in ms if x]
                m = ms[-1] if ms else None
            if not m:
                fallback("blend: blending on with no set_blend_mode_* above -> premultiplied_alpha")
                res.append((True, "premultiplied_alpha"))
            else:
                res.append((True, m.group(1)))
    return list(OrderedDict.fromkeys(res))


def depth_state(text, funcs, pos):
    t = [h for h, _ in state_at(text, funcs, pos, DTEST)]
    w = [h for h, _ in state_at(text, funcs, pos, DWRITE)]
    test = t[-1].group(2) if t and t[-1].group(2) else "off"
    write = 1 if w and w[-1].group(1) == "enable_depth_write" else 0
    return f"{test}/{write}"


# ---------------------------------------------------------------- samplers

def samplers(mvtw):
    mod, vertex, gpu, init = read("renderer/mod.rs"), read("renderer/vertex.rs"), read("renderer/gpu_buffer.rs"), read("renderer/init.rs")
    slot = {k: int(v) for k, v in re.findall(r"TextureSampler::(\w+) => TextureSlot\((\d+)\)", mod)}
    vmin = int(re.search(r"PARTII_VERTEX_TEXTURE_MIN_HEIGHT: i32 = (\d+);", vertex).group(1))
    gmin = int(re.search(r"PARTII_GPU_BUFFER_MIN_HEIGHT: i32 = (\d+);", mod).group(1))
    vfilter = re.search(r"needed_height\.max\(PARTII_VERTEX_TEXTURE_MIN_HEIGHT\),\s*TextureFilter::(\w+)", vertex).group(1)
    gfilter = re.search(r"max\(Self::PARTII_GPU_BUFFER_MIN_HEIGHT\);.*?TextureFilter::(\w+)", mod, re.S).group(1)
    fmt = dict(re.findall(r"(\w+)_texture: VertexDataTexture::new\(api::ImageFormat::(\w+)\)", vertex))
    bound = re.findall(r"TextureSampler::(\w+),\s*&self\.(\w+)_texture", vertex)
    units = []
    for sampler, tex in bound:
        units.append((slot[sampler], fmt[tex], mvtw, vmin, vfilter))
    for suffix, f in re.findall(r"unsafe impl Texel for GpuBufferBlock(\w) \{\s*fn image_format\(\) -> ImageFormat \{ ImageFormat::(\w+) \}", gpu):
        units.append((slot["GpuBuffer" + suffix], f, mvtw, gmin, gfilter))
    fallback("samplers: GpuBufferBlockF/I bind on TextureSampler::GpuBufferF/I by their suffix")
    d = re.search(r"dither_matrix_texture = if options\.enable_dithering.*?create_texture\(\s*ImageBufferKind::\w+,\s*ImageFormat::(\w+),\s*(\d+),\s*(\d+),\s*TextureFilter::(\w+)", init, re.S)
    units.append((slot["Dither"], d.group(1), int(d.group(2)), int(d.group(3)), d.group(4)))
    fallback("samplers: the dither matrix (made only with enable_dithering) is in every state; Servo sets enable_dithering")
    pot = lambda v: v > 0 and v & (v - 1) == 0
    fixed = [(u, f, pot(w), pot(h), flt) for u, f, w, h, flt in units]
    # The gate's rule (unchanged in v2): clip mask R8 linear power-of-two; colour source RGBA8 linear, pot and npot.
    fixed.append((slot["ClipMask"], "R8", True, True, "Linear"))
    color0 = [(slot["Color0"], "RGBA8", p, p, "Linear") for p in (True, False)]
    return sorted(fixed), color0


# ---------------------------------------------------------------- G

def target_format(name, fs):
    if name.startswith("composite"):
        return "default"
    if name.startswith("cs_clip") or (name.startswith("cs_") and "ALPHA_TARGET" in fs):
        return "R8"
    return "RGBA8"


def generate(table_file):
    programs, mvtw = shader_table(table_file)
    shade = strip_comments(read("renderer/shade.rs"))
    mod = strip_comments(read("renderer/mod.rs"))
    batch = read("batch.rs") + read("quad.rs")
    pic = read("picture_textures.rs")
    pm = re.search(r"format: ImageFormat::(\w+),[^}]*?has_depth: (true|false)", pic, re.S)
    pic_fmt, pic_depth = pm.group(1), pm.group(2) == "true"
    variants = blend_variants(mod)
    freq = Counter(re.findall(r"BlendMode::(\w+)", batch))
    # The alpha pass's BlendMode -> device call (draw_alpha_batch_container).
    dac = fn_body(mod, "draw_alpha_batch_container")
    mode_call = {}
    guard_call = None
    for pat, arm in match_arms(dac[dac.index("match batch.key.blend_mode"):]):
        c = re.search(r"set_blend_mode_(\w+)\(", arm)
        if pat.startswith("_ if"):
            guard_call = c.group(1) if c else None
            continue
        v = re.search(r"BlendMode::(\w+)", pat)
        if v and c:
            mode_call[v.group(1)] = c.group(1) + (":Multiply" if "(mode)" in arm else "")
    if "Advanced" in mode_call:
        fallback("blend: BlendMode::Advanced(mode) carries the page's mix-blend-mode -> MixBlendMode::Multiply")

    def pick(modes):
        ms = [m for m in modes if m != "None"]
        return max(ms, key=lambda m: (freq[m], -variants.index(m))) if ms else None

    fields = shaders_fields(shade)
    acc = accessors(shade, fields)
    bh = handle_features(shade, "BrushShader")
    bmodes = brush_handle_modes(shade, variants)
    th = text_handles(shade)
    tguard = text_guard_handle(shade)
    tmodes = text_field_modes(shade, variants)

    # Programs of each field: the table programs of the field's name whose features include the field's
    # base features; when another field of the same name has more specific base features that the
    # program also has (brush_opacity / brush_opacity_aa, ps_text_run / its dual-source set), that field
    # owns it. A field without literal base features (filled in a loop) owns every program of its name.
    def field_programs(f):
        k, n, fs = fields[f]
        out = []
        for name, pfs in programs:
            if name != n:
                continue
            if fs is not None:
                if not fs <= set(pfs):
                    continue
                if any(g != f and gfs is not None and fs < gfs and gfs <= set(pfs)
                       for g, (_, gn, gfs) in fields.items() if gn == n):
                    continue
            out.append((name, pfs))
        return out

    contexts = {}  # (name, features) -> set of (target, blend, depth)

    def add(p, target, blend, depth):
        contexts.setdefault(p, set()).add((target, blend, depth))

    for rel, text, funcs, pos, a, alpha_forced in bind_sites(acc):
        f = enclosing(funcs, pos)
        depth_fn = f[0] == "draw_picture_cache_target" or (
            rel == "renderer/mod.rs" and re.search(r"\.%s\(" % f[0], fn_body(mod, "draw_picture_cache_target")))
        if depth_fn and not pic_depth:
            depth_fn = False
        for on, mode in blend_states(text, funcs, pos):
            dstate = depth_state(text, funcs, pos) if depth_fn else "off/0"
            for fld in acc[a]:
                kind = fields[fld][0]
                for p in field_programs(fld):
                    name, pfs = p
                    tgt = (pic_fmt + "+d") if depth_fn else target_format(name, pfs)
                    if a not in ("get", "get_handle"):
                        add(p, tgt, mode if on else "off", dstate)
                        continue
                    # A batch site: the program follows the batch's BlendMode.
                    if kind == "brush":
                        h = owner(pfs, {k: set(v) for k, v in bh.items()})
                        cand = [(m, al) for m, al in bmodes.get(h, [])
                                if al is None or al == alpha_forced or (not alpha_forced and al is False)]
                        if alpha_forced:
                            cand = [(m, al) for m, al in cand if al is not False]
                        ms = [m for m, _ in cand]
                    elif kind == "text":
                        h = owner(pfs, {k: set(v) for k, v in th.items()})
                        ms = ["*"] if h == tguard else list(tmodes.get(fld, []))
                        if "ALPHA_PASS" in pfs and "None" in ms:
                            fallback("blend: text programs carry ALPHA_PASS and are never drawn at an opaque site "
                                     "(TextRun's `_` arm also matches BlendMode::None, which text batches never use)")
                            ms = [m for m in ms if m != "None"]
                    else:
                        ms = ["*"]
                    if not on:
                        if "*" in ms or "None" in ms:
                            add(p, tgt, "off", dstate)
                        continue
                    if "*" in ms and kind in ("brush", "text") and guard_call and len(ms) == 1:
                        add(p, tgt, guard_call, dstate)
                        continue
                    m = pick(variants if "*" in ms else ms)
                    if m is None:
                        continue
                    add(p, tgt, mode_call.get(m, "premultiplied_alpha"), dstate)

    fallback("target: format by the gate's name rule (composite_* default framebuffer, cs_clip_* and ALPHA_TARGET "
             "cs_* R8, the rest RGBA8): render-target formats are picked per task at run time")
    fallback("target: draw_alpha_batch_container's sites use the picture-cache tile, the caller it is read through "
             "(it also draws off-screen colour targets, whose depth is per task)")
    fixed, color0 = samplers(mvtw)
    lines = []
    for p in sorted(contexts, key=lambda q: full_name(*q)):
        for tgt, blend, depth in sorted(contexts[p]):
            for c in color0:
                units = sorted([u for u in fixed if u[0] != c[0]] + [c])
                us = ";".join(f"{u}:{f}:{int(pw)}:{int(ph)}:{flt}" for u, f, pw, ph, flt in units)
                lines.append(f"{full_name(*p)}|{tgt}|{blend}|{depth}|{us}")
    unreached = [full_name(*p) for p in programs if p not in contexts]
    return lines, len(contexts), unreached


def sha(paths, base):
    h = hashlib.sha256()
    for p in paths:
        h.update(p.encode() + b"\0")
        with open(os.path.join(base, p), "rb") as f:
            h.update(f.read())
    return h.hexdigest()[:16]


def render(table_file):
    lines, nprog, unreached = generate(table_file)
    lock = read(os.path.join("..", "..", "..", "Cargo.lock"))
    wb = re.search(r'name = "webrender_build"\nversion = "([^"]+)"\nsource = "[^"]+"\nchecksum = "(\w+)"', lock)
    head = [
        f"# partii-base-set format {FORMAT}",
        "# Partii (optb): WebRender's generic base set G, generated by third_party/webrender/partii/gen_base_set.py",
        "# (runtime harness/perf/wr-optb-gate.txt, generator rule v2). Never edit; regenerate.",
        f"# generator {sha(GENERATOR, WR)}",
        f"# webrender-src {sha(INPUTS, SRC)} ({' '.join(INPUTS)})",
        f"# webrender_build {wb.group(1)} {wb.group(2)[:16]}",
        f"# states {len(lines)} programs {nprog}",
    ]
    head += [f"# fallback: {f}" for f in FALLBACKS]
    head += [f"# no bind site found: {u}" for u in unreached]
    head.append("# program|target|blend|depth test/write|unit:format:pot_w:pot_h:filter;...")
    return "\n".join(head + lines) + "\n"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--check", action="store_true", help="fail unless the committed file equals a fresh one")
    ap.add_argument("--table", help="base-gen output to use instead of running it")
    ap.add_argument("--out", default=OUT)
    a = ap.parse_args()
    text = render(a.table)
    if a.check:
        old = open(a.out, encoding="utf-8").read() if os.path.exists(a.out) else ""
        if old != text:
            sys.stderr.write("partii-base-set: STALE (regenerate with gen_base_set.py)\n")
            import difflib
            sys.stderr.writelines(list(difflib.unified_diff(old.splitlines(True), text.splitlines(True), "committed", "fresh"))[:80])
            return 1
        print("partii-base-set: OK (committed file equals a fresh one)")
        return 0
    with open(a.out, "w", encoding="utf-8") as f:
        f.write(text)
    print(text.splitlines()[6])
    return 0


if __name__ == "__main__":
    sys.exit(main())
