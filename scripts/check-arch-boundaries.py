#!/usr/bin/env python3
"""Enforce Lux architectural boundaries and production-code safety invariants.

Checks Rust layer dependency direction and panic-safety rules across `src/**`
(excluding `#[cfg(test)]` code and test-only files). Designed to run in CI via
`scripts/check-all.sh` so architectural entropy cannot silently regress.

Usage:
    python3 scripts/check-arch-boundaries.py
"""

from __future__ import annotations

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
SRC_DIR = ROOT / "src"

TEST_ONLY_FILE_SUFFIXES = ("_tests.rs", "_benchmarks.rs")
TEST_ONLY_FILENAMES = {"tests.rs"}

# (layer_prefix, forbidden_patterns_with_descriptions)
RUST_LAYER_RULES: list[tuple[str, list[tuple[re.Pattern[str], str]]]] = [
    (
        "src/domain/",
        [
            (
                re.compile(r"\bcrate::(?!domain\b)[a-z_][a-z0-9_]*"),
                "domain is a pure leaf layer and must not import other crate modules",
            ),
        ],
    ),
    (
        "src/clock.rs",
        [
            (
                re.compile(r"\bcrate::[a-z_][a-z0-9_]*"),
                "clock.rs is a pure leaf module and must not import other crate modules",
            ),
        ],
    ),
    (
        "src/security.rs",
        [
            (
                re.compile(r"\bcrate::[a-z_][a-z0-9_]*"),
                "security.rs is a pure leaf module and must not import other crate modules",
            ),
        ],
    ),
    (
        "src/config/",
        [
            (
                re.compile(r"\bcrate::(api|application|auth|storage)\b"),
                "config must not depend upward on api/application/auth/storage",
            ),
        ],
    ),
    (
        "src/network.rs",
        [
            (
                re.compile(r"\bcrate::(api|application|auth|storage)\b"),
                "network must not depend upward on api/application/auth/storage",
            ),
        ],
    ),
    (
        "src/storage/",
        [
            (
                re.compile(r"\bcrate::(api|application|auth)\b"),
                "storage must not depend upward on api/application/auth",
            ),
        ],
    ),
    (
        "src/application/",
        [
            (
                re.compile(r"\bcrate::api\b"),
                "application must not depend upward on api",
            ),
            (
                re.compile(r"\bDatabaseBackend::"),
                "application must not branch on DatabaseBackend:: (expose capabilities on Database in storage)",
            ),
        ],
    ),
    (
        "src/api/",
        [
            (
                re.compile(r"\bsqlx::|\buse\s+sqlx\b"),
                "api handlers must not import sqlx directly (SQL stays in storage)",
            ),
        ],
    ),
]

PANIC_PATTERNS: list[tuple[re.Pattern[str], str]] = [
    (re.compile(r"\.unwrap\s*\("), ".unwrap() is forbidden in production code"),
    (re.compile(r"\.expect\s*\("), ".expect() is forbidden in production code"),
    (re.compile(r"\.unwrap_err\s*\("), ".unwrap_err() is forbidden in production code"),
    (re.compile(r"\.expect_err\s*\("), ".expect_err() is forbidden in production code"),
    (re.compile(r"\.unwrap_unchecked\s*\("), ".unwrap_unchecked() is forbidden in production code"),
    (re.compile(r"\bpanic!\s*\("), "panic!() is forbidden in production code"),
    (re.compile(r"\btodo!\s*\("), "todo!() is forbidden in production code"),
    (re.compile(r"\bunimplemented!\s*\("), "unimplemented!() is forbidden in production code"),
]

API_DIRECT_DATABASE_RE = re.compile(r"\.database\s*\(\s*\)")

# Per-file ceiling for direct `.database()` calls in `src/api/**` production code.
# Any `src/api/**` file not listed here has a strict ceiling of 0. Ceilings may only
# decrease as handlers are migrated to `src/application/` services (never increase).
API_DIRECT_DATABASE_BUDGET: dict[str, int] = {
    "src/api/admin/admin_dashboard.rs": 1,
    "src/api/admin/admin_health.rs": 1,
    "src/api/admin/admin_items.rs": 1,
    "src/api/admin/admin_jobs.rs": 5,
    "src/api/admin/admin_metadata.rs": 2,
    "src/api/admin/admin_scheduled_tasks.rs": 9,
    "src/api/admin/admin_settings.rs": 4,
    "src/api/admin/admin_transcoding.rs": 2,
    "src/api/admin/admin_user_invitations.rs": 4,
    "src/api/admin/admin_user_registrations.rs": 3,
    "src/api/admin/admin_users/crud_and_access.rs": 7,
    "src/api/admin/admin_users/presets_and_copy.rs": 11,
    "src/api/admin/admin_users/sessions_and_blacklist.rs": 17,
    "src/api/emby_catalog/item_detail.rs": 2,
    "src/api/emby_catalog/item_dto.rs": 2,
    "src/api/emby_catalog/listing.rs": 2,
    "src/api/emby_catalog/views_and_facets.rs": 2,
    "src/api/emby_handlers/auth_and_session.rs": 7,
    "src/api/emby_handlers/mod.rs": 4,
    "src/api/emby_handlers/users_and_collections.rs": 4,
    "src/api/lux_people.rs": 3,
    "src/api/media/images.rs": 1,
    "src/api/media/lux_catalog.rs": 10,
    "src/api/media/lux_item.rs": 5,
    "src/api/media/streaming.rs": 1,
    "src/api/playback/emby_info.rs": 1,
    "src/api/playback/emby_sessions.rs": 5,
    "src/api/playback/lux_web.rs": 4,
    "src/api/playback/user_item_flags.rs": 2,
    "src/api/state.rs": 1,
    "src/api/users/account_and_sessions.rs": 10,
    "src/api/users/registration.rs": 5,
    "src/api/users/setup_and_auth.rs": 6,
}

CFG_TEST_RE = re.compile(r"#\s*\[\s*cfg\s*\([^]]*\btest\b[^]]*\)\s*\]")


def strip_comments_and_strings(source: str) -> str:
    """Replace Rust comments and string/char literals with spaces while preserving line numbers."""
    out: list[str] = []
    i = 0
    n = len(source)
    while i < n:
        ch = source[i]
        # Line comment
        if ch == "/" and i + 1 < n and source[i + 1] == "/":
            while i < n and source[i] != "\n":
                out.append(" ")
                i += 1
            continue
        # Block comment (supports nesting)
        if ch == "/" and i + 1 < n and source[i + 1] == "*":
            depth = 1
            out.extend((" ", " "))
            i += 2
            while i < n and depth > 0:
                if source[i] == "/" and i + 1 < n and source[i + 1] == "*":
                    depth += 1
                    out.extend((" ", " "))
                    i += 2
                elif source[i] == "*" and i + 1 < n and source[i + 1] == "/":
                    depth -= 1
                    out.extend((" ", " "))
                    i += 2
                else:
                    out.append("\n" if source[i] == "\n" else " ")
                    i += 1
            continue
        # Raw string literal r#"..."# or br#"..."#
        if (ch == "r" or (ch == "b" and i + 1 < n and source[i + 1] == "r")) and i + 1 < n:
            j = i + (2 if ch == "b" else 1)
            hashes = 0
            while j < n and source[j] == "#":
                hashes += 1
                j += 1
            if j < n and source[j] == '"':
                out.extend(" " * (j - i + 1))
                i = j + 1
                closing = '"' + ("#" * hashes)
                while i < n:
                    if source.startswith(closing, i):
                        out.extend(" " * len(closing))
                        i += len(closing)
                        break
                    out.append("\n" if source[i] == "\n" else " ")
                    i += 1
                continue
        # Normal string literal "..." or b"..."
        if ch == '"' or (ch == "b" and i + 1 < n and source[i + 1] == '"'):
            if ch == "b":
                out.append(" ")
                i += 1
            out.append(" ")
            i += 1
            while i < n:
                if source[i] == "\\" and i + 1 < n:
                    out.append("\n" if source[i] == "\n" else " ")
                    out.append("\n" if source[i + 1] == "\n" else " ")
                    i += 2
                    continue
                if source[i] == '"':
                    out.append(" ")
                    i += 1
                    break
                out.append("\n" if source[i] == "\n" else " ")
                i += 1
            continue
        # Char literal ('a', '\n', '\x7f') vs lifetime ('a, 'static)
        if ch == "'":
            if i + 2 < n and source[i + 1] == "\\":
                k = i + 2
                while k < n and k <= i + 10 and source[k] not in ("'", "\n"):
                    k += 1
                if k < n and source[k] == "'":
                    out.extend(" " * (k - i + 1))
                    i = k + 1
                    continue
            elif i + 2 < n and source[i + 1] != "\n" and source[i + 2] == "'":
                out.extend((" ", " ", " "))
                i += 3
                continue
        out.append(ch)
        i += 1
    return "".join(out)


def strip_cfg_test_items(sanitized: str) -> str:
    """Blank out items annotated with `#[cfg(test)]` (or `#[cfg(all(test, ...))]`), preserving lines."""
    chars = list(sanitized)
    n = len(chars)
    pos = 0
    while True:
        match = CFG_TEST_RE.search(sanitized, pos)
        if not match:
            break
        start = match.start()
        i = match.end()
        # Skip whitespace and any chained attributes #[...]
        while i < n:
            if chars[i].isspace():
                i += 1
            elif chars[i] == "#":
                bracket_depth = 0
                i += 1
                while i < n and chars[i].isspace():
                    i += 1
                if i < n and chars[i] == "[":
                    bracket_depth = 1
                    i += 1
                    while i < n and bracket_depth > 0:
                        if chars[i] == "[":
                            bracket_depth += 1
                        elif chars[i] == "]":
                            bracket_depth -= 1
                        i += 1
                else:
                    break
            else:
                break
        # Scan until either `;` (for `mod foo;` / `use ...;` / `const ...;`) or matching `{ ... }`
        brace_depth = 0
        saw_brace = False
        while i < n:
            c = chars[i]
            if c == "{":
                brace_depth += 1
                saw_brace = True
            elif c == "}":
                brace_depth -= 1
                if saw_brace and brace_depth == 0:
                    i += 1
                    break
            elif c == ";" and not saw_brace:
                i += 1
                break
            i += 1
        for k in range(start, i):
            if chars[k] != "\n":
                chars[k] = " "
        pos = i
    return "".join(chars)


def extract_production_code(source: str) -> str:
    sanitized = strip_comments_and_strings(source)
    return strip_cfg_test_items(sanitized)


def is_test_only_rust_file(path: pathlib.Path) -> bool:
    name = path.name
    return (
        name in TEST_ONLY_FILENAMES
        or any(name.endswith(sfx) for sfx in TEST_ONLY_FILE_SUFFIXES)
        or any(part.endswith("_tests") for part in path.parts)
    )


def check_api_database_ratchet(
    rel_path: str,
    prod_code: str,
    budget: dict[str, int] = API_DIRECT_DATABASE_BUDGET,
) -> list[str]:
    if not rel_path.startswith("src/api/"):
        return []
    actual = len(API_DIRECT_DATABASE_RE.findall(prod_code))
    allowed = budget.get(rel_path, 0)
    if actual > allowed:
        return [
            f"{rel_path}: direct `.database()` calls ({actual}) exceed ratchet ceiling ({allowed}); route new persistence access through src/application/ services"
        ]
    return []


def check_rust_file(
    rel_path: str,
    source: str,
    api_db_budget: dict[str, int] = API_DIRECT_DATABASE_BUDGET,
) -> list[str]:
    violations: list[str] = []
    prod = extract_production_code(source)
    lines = prod.splitlines()

    matching_rules: list[tuple[re.Pattern[str], str]] = []
    for prefix, rules in RUST_LAYER_RULES:
        if rel_path == prefix or rel_path.startswith(prefix):
            matching_rules.extend(rules)

    for lineno, line in enumerate(lines, 1):
        for pattern, message in matching_rules:
            if pattern.search(line):
                violations.append(f"{rel_path}:{lineno}: {message}")
        for pattern, message in PANIC_PATTERNS:
            if pattern.search(line):
                violations.append(f"{rel_path}:{lineno}: {message}")

    violations.extend(check_api_database_ratchet(rel_path, prod, api_db_budget))
    return violations


def run_rust_checks(root: pathlib.Path = ROOT) -> list[str]:
    violations: list[str] = []
    src_dir = root / "src"
    seen_files: set[str] = set()
    for path in sorted(src_dir.rglob("*.rs")):
        if is_test_only_rust_file(path):
            continue
        rel_path = path.relative_to(root).as_posix()
        seen_files.add(rel_path)
        text = path.read_text(encoding="utf-8")
        violations.extend(check_rust_file(rel_path, text))
    for budgeted_path in sorted(API_DIRECT_DATABASE_BUDGET):
        if budgeted_path not in seen_files:
            violations.append(
                f"{budgeted_path}: stale entry in API_DIRECT_DATABASE_BUDGET (file no longer exists)"
            )
    return violations


TS_IMPORT_RE = re.compile(
    r"""(?:import|export)\s+(?:type\s+)?(?:[^"'()]*?\s+from\s+)?["']([^"']+)["']|import\(\s*["']([^"']+)["']\s*\)""",
    re.MULTILINE,
)

# (source_prefix, forbidden_target_prefixes, reason)
WEB_LAYER_RULES: list[tuple[str, tuple[str, ...], str]] = [
    (
        "web/src/lib/",
        ("web/src/features/", "web/src/components/", "web/src/app/"),
        "web/src/lib must not depend upward on features/components/app",
    ),
    (
        "web/src/components/ui/",
        ("web/src/features/", "web/src/app/"),
        "web/src/components/ui must stay feature-agnostic",
    ),
    (
        "web/src/features/media/",
        ("web/src/features/home/",),
        "web/src/features/media must not depend on web/src/features/home (use web/src/lib/media)",
    ),
    (
        "web/src/features/detail/",
        ("web/src/features/activity/",),
        "web/src/features/detail must not depend on web/src/features/activity (use web/src/lib/realtime)",
    ),
    (
        "web/src/features/home/",
        ("web/src/features/activity/",),
        "web/src/features/home must not depend on web/src/features/activity (use web/src/lib/realtime)",
    ),
]


def strip_ts_comments(source: str) -> str:
    """Strip // and /* */ comments from TypeScript source so commented imports are ignored."""
    out: list[str] = []
    i = 0
    n = len(source)
    while i < n:
        ch = source[i]
        if ch in ('"', "'", "`"):
            quote = ch
            out.append(ch)
            i += 1
            while i < n:
                if source[i] == "\\" and i + 1 < n:
                    out.append(source[i])
                    out.append(source[i + 1])
                    i += 2
                    continue
                out.append(source[i])
                if source[i] == quote:
                    i += 1
                    break
                i += 1
            continue
        if ch == "/" and i + 1 < n and source[i + 1] == "/":
            while i < n and source[i] != "\n":
                out.append(" ")
                i += 1
            continue
        if ch == "/" and i + 1 < n and source[i + 1] == "*":
            out.extend((" ", " "))
            i += 2
            while i < n:
                if source[i] == "*" and i + 1 < n and source[i + 1] == "/":
                    out.extend((" ", " "))
                    i += 2
                    break
                out.append("\n" if source[i] == "\n" else " ")
                i += 1
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def resolve_ts_import(
    source_file: pathlib.Path, specifier: str, existing_files: set[pathlib.Path]
) -> pathlib.Path | None:
    if not specifier.startswith("."):
        return None
    # Strip query suffixes like `?worker` or `?url`
    clean_specifier = specifier.split("?", 1)[0]
    base = (source_file.parent / clean_specifier).resolve()
    suffix = base.suffix.lower()
    if suffix in {".css", ".scss", ".svg", ".png", ".jpg", ".webp", ".json", ".wasm", ".woff2"}:
        return None
    candidates = [base]
    if suffix == "":
        candidates.extend(
            [
                base.with_suffix(".ts"),
                base.with_suffix(".tsx"),
                base / "index.ts",
                base / "index.tsx",
            ]
        )
    elif suffix in {".js", ".jsx", ".mjs"}:
        candidates.extend([base.with_suffix(".ts"), base.with_suffix(".tsx")])
    for candidate in candidates:
        if candidate in existing_files:
            return candidate
    return None


def find_web_cycles(graph: dict[str, list[str]]) -> list[list[str]]:
    """Find directed cycles deterministically using DFS coloring."""
    WHITE, GRAY, BLACK = 0, 1, 2
    color: dict[str, int] = {node: WHITE for node in graph}
    stack: list[str] = []
    cycles: list[list[str]] = []
    seen_canonical: set[tuple[str, ...]] = set()

    def dfs(node: str) -> None:
        color[node] = GRAY
        stack.append(node)
        for neighbor in graph.get(node, ()):
            if neighbor not in color:
                continue
            if color[neighbor] == GRAY:
                idx = stack.index(neighbor)
                cycle = stack[idx:]
                min_idx = min(range(len(cycle)), key=lambda i: cycle[i])
                canonical = tuple(cycle[min_idx:] + cycle[:min_idx])
                if canonical not in seen_canonical:
                    seen_canonical.add(canonical)
                    cycles.append(list(canonical) + [canonical[0]])
            elif color[neighbor] == WHITE:
                dfs(neighbor)
        stack.pop()
        color[node] = BLACK

    for node in sorted(graph):
        if color[node] == WHITE:
            dfs(node)
    return cycles


def run_web_checks(root: pathlib.Path = ROOT) -> tuple[list[str], int]:
    web_src = root / "web" / "src"
    if not web_src.exists():
        return [], 0
    files = sorted(
        p.resolve()
        for p in web_src.rglob("*")
        if p.is_file() and p.suffix in {".ts", ".tsx"} and not p.name.endswith(".d.ts")
    )
    existing = set(files)
    root_resolved = root.resolve()
    graph: dict[str, list[str]] = {}
    violations: list[str] = []

    for path in files:
        rel_src = path.relative_to(root_resolved).as_posix()
        text = strip_ts_comments(path.read_text(encoding="utf-8"))
        edges: list[str] = []
        for match in TS_IMPORT_RE.finditer(text):
            specifier = match.group(1) or match.group(2)
            if not specifier:
                continue
            target = resolve_ts_import(path, specifier, existing)
            if target is None:
                continue
            rel_target = target.relative_to(root_resolved).as_posix()
            edges.append(rel_target)
            for src_prefix, forbidden_targets, reason in WEB_LAYER_RULES:
                if rel_src.startswith(src_prefix) and any(
                    rel_target.startswith(bad) for bad in forbidden_targets
                ):
                    violations.append(f"{rel_src} -> {rel_target}: {reason}")
        graph[rel_src] = sorted(set(edges))

    for cycle in find_web_cycles(graph):
        violations.append(f"web import cycle: {' -> '.join(cycle)}")

    return violations, len(files)


def main() -> int:
    rust_violations = run_rust_checks(ROOT)
    web_violations, web_files = run_web_checks(ROOT)
    violations = rust_violations + web_violations
    if violations:
        for violation in violations:
            print(f"arch boundary violation: {violation}", file=sys.stderr)
        print(f"arch boundaries failed: {len(violations)} violation(s)", file=sys.stderr)
        return 1
    rust_files = sum(
        1 for path in SRC_DIR.rglob("*.rs") if not is_test_only_rust_file(path)
    )
    print(
        f"arch boundaries ok: {rust_files} Rust production files, {web_files} Web TS/TSX files verified"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
