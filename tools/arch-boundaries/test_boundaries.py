import importlib.util
import pathlib
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT_PATH = ROOT / "scripts" / "check-arch-boundaries.py"

spec = importlib.util.spec_from_file_location("check_arch_boundaries", SCRIPT_PATH)
assert spec is not None and spec.loader is not None
arch = importlib.util.module_from_spec(spec)
spec.loader.exec_module(arch)


class ArchBoundaryChecksTest(unittest.TestCase):
    def test_rejects_storage_importing_application_in_production(self) -> None:
        source = "use crate::application::user_access_rules::IpCidr;\npub fn f() {}\n"
        violations = arch.check_rust_file("src/storage/access_changes.rs", source)
        self.assertEqual(len(violations), 1)
        self.assertIn("storage must not depend upward", violations[0])

    def test_allows_storage_importing_application_inside_cfg_test(self) -> None:
        source = (
            "pub fn prod() -> i32 { 1 }\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            "    use crate::application::libraries::LibraryService;\n"
            "    #[test]\n"
            "    fn t() { let _ = Some(1).unwrap(); }\n"
            "}\n"
        )
        violations = arch.check_rust_file("src/storage/sample.rs", source)
        self.assertEqual(violations, [])

    def test_rejects_network_importing_application(self) -> None:
        source = "pub fn is_remote() -> bool { !crate::application::user_access_rules::is_private_or_loopback(ip) }\n"
        violations = arch.check_rust_file("src/network.rs", source)
        self.assertEqual(len(violations), 1)
        self.assertIn("network must not depend upward", violations[0])

    def test_rejects_domain_importing_other_crate_modules(self) -> None:
        self.assertEqual(
            arch.check_rust_file("src/domain/ids.rs", "use crate::domain::time::now;\n"),
            [],
        )
        violations = arch.check_rust_file("src/domain/ids.rs", "use crate::config::Config;\n")
        self.assertEqual(len(violations), 1)

    def test_rejects_unwrap_in_production_but_ignores_comments_and_strings(self) -> None:
        clean = (
            "// Do not call foo.unwrap() here\n"
            'let msg = "panic!(should not trigger)";\n'
            'let raw = r#"x.expect("ignored")"#;\n'
            "/* .unwrap() inside /* nested */ block comment */\n"
        )
        self.assertEqual(arch.check_rust_file("src/application/foo.rs", clean), [])

        bad = "pub fn boom(v: Option<i32>) -> i32 { v.unwrap() }\n"
        violations = arch.check_rust_file("src/application/foo.rs", bad)
        self.assertEqual(len(violations), 1)
        self.assertIn(".unwrap()", violations[0])

    def test_rejects_sqlx_in_api(self) -> None:
        bad = "use sqlx::Row;\n"
        violations = arch.check_rust_file("src/api/media.rs", bad)
        self.assertEqual(len(violations), 1)
        self.assertIn("sqlx", violations[0])

    def test_rejects_database_backend_branch_in_application(self) -> None:
        bad = "fn f(b: DatabaseBackend) -> bool { matches!(b, DatabaseBackend::Sqlite) }\n"
        violations = arch.check_rust_file("src/application/admin_health.rs", bad)
        self.assertEqual(len(violations), 1)
        self.assertIn("DatabaseBackend::", violations[0])

    def test_detects_web_import_cycles(self) -> None:
        graph = {
            "web/src/a.ts": ["web/src/b.ts"],
            "web/src/b.ts": ["web/src/a.ts"],
            "web/src/c.ts": ["web/src/d.ts"],
            "web/src/d.ts": [],
        }
        cycles = arch.find_web_cycles(graph)
        self.assertEqual(cycles, [["web/src/a.ts", "web/src/b.ts", "web/src/a.ts"]])

    def test_ignores_commented_out_ts_imports(self) -> None:
        stripped = arch.strip_ts_comments(
            '// import { x } from "../features/home/media";\n'
            '/* import { y } from "../features/home/media"; */\n'
            'import { z } from "./ok";\n'
        )
        matches = [m.group(1) or m.group(2) for m in arch.TS_IMPORT_RE.finditer(stripped)]
        self.assertEqual(matches, ["./ok"])

    def test_rejects_new_direct_database_calls_in_api_files(self) -> None:
        source = "async fn h(state: &ReadyAppState) { let _ = state.database(); }\n"
        violations = arch.check_rust_file(
            "src/api/admin/admin_libraries.rs", source, api_db_budget={}
        )
        self.assertEqual(len(violations), 1)
        self.assertIn("exceed ratchet ceiling (0)", violations[0])

    def test_enforces_per_file_api_database_ratchet_ceiling(self) -> None:
        budget = {"src/api/sample.rs": 1}
        ok_source = (
            "async fn h(state: &ReadyAppState) { let _ = state.database(); }\n"
            "// state.database() in comment does not count\n"
            "#[cfg(test)]\n"
            "mod tests { fn t(state: &ReadyAppState) { let _ = state.database(); } }\n"
        )
        self.assertEqual(
            arch.check_rust_file("src/api/sample.rs", ok_source, api_db_budget=budget),
            [],
        )
        over_source = (
            "async fn h(state: &ReadyAppState) {\n"
            "    let _ = state.database();\n"
            "    let _ = state.database();\n"
            "}\n"
        )
        violations = arch.check_rust_file(
            "src/api/sample.rs", over_source, api_db_budget=budget
        )
        self.assertEqual(len(violations), 1)
        self.assertIn("(2) exceed ratchet ceiling (1)", violations[0])


if __name__ == "__main__":
    unittest.main()
