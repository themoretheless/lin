"""End-to-end unittest suite for `lin_py` ctypes bindings and PEP 427 wheel packaging (`LIN-1949`)."""

from __future__ import annotations

import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

PROJECT_DIR = Path(__file__).resolve().parent.parent
if str(PROJECT_DIR) not in sys.path:
    sys.path.insert(0, str(PROJECT_DIR))

from lin_py import (  # noqa: E402
    LIN_ABI_VERSION,
    LIN_ERR_CHECK,
    LIN_ERR_CLOSED,
    LIN_ERR_INVALID_UTF8,
    LIN_ERR_PARSE,
    LinCheckError,
    LinClosedError,
    LinDb,
    LinError,
    LinParseError,
    LinUtf8Error,
    __version__,
    abi_version,
    version,
)
from lin_py.wheel_builder import (  # noqa: E402
    REQUIRED_PLATFORMS,
    REQUIRED_PYTHON_VERSIONS,
    build_wheel,
    validate_wheel_matrix,
    verify_wheel,
)


class TestLinPyBindings(unittest.TestCase):
    def test_abi_and_version_parity(self) -> None:
        self.assertEqual(abi_version(), LIN_ABI_VERSION)
        self.assertEqual(version(), __version__)
        self.assertEqual(version(), "1.0.0")

    def test_in_memory_ddl_insert_query_update_delete(self) -> None:
        with LinDb.open_memory() as db:
            self.assertFalse(db.closed)
            db.execute("col items { name: text, qty: i64, active: bool }")
            affected = db.execute(
                'insert items [ '
                '{ name: "bolt", qty: 25, active: true }, '
                '{ name: "nut", qty: 40, active: true }, '
                '{ name: "washer", qty: 5, active: false } '
                ']'
            )
            self.assertEqual(affected, 3)

            rows = db.query("items | active == true and qty >= 20 | sort qty desc | { name, qty }")
            self.assertEqual(
                rows,
                [
                    {"name": "nut", "qty": 40},
                    {"name": "bolt", "qty": 25},
                ],
            )

            updated = db.execute('update items[name == "bolt"] cas each { qty: 30 }')
            self.assertEqual(updated, 1)

            deleted = db.execute("delete items[active == false] cas each")
            self.assertEqual(deleted, 1)

            remaining = db.query("items | sort qty asc | { name, qty }")
            self.assertEqual(
                remaining,
                [
                    {"name": "bolt", "qty": 30},
                    {"name": "nut", "qty": 40},
                ],
            )
            db.checkpoint()

        self.assertTrue(db.closed)
        # Idempotent second close
        db.close()
        with self.assertRaises(LinClosedError) as ctx:
            db.query("items")
        self.assertEqual(ctx.exception.code, LIN_ERR_CLOSED)

    def test_persistent_open_checkpoint_close_and_reopen(self) -> None:
        with tempfile.TemporaryDirectory(prefix="lin-py-durable-") as tmp:
            db_dir = Path(tmp) / "store"
            with LinDb.open(db_dir) as db:
                db.execute("col ledger { acct: text, cents: i64 }")
                n = db.execute(
                    'insert ledger [ { acct: "alpha", cents: 1500 }, { acct: "beta", cents: 2700 } ]'
                )
                self.assertEqual(n, 2)
                db.checkpoint()

            with LinDb.open(db_dir) as reopened:
                rows = reopened.query("ledger | sort cents asc | { acct, cents }")
                self.assertEqual(
                    rows,
                    [
                        {"acct": "alpha", "cents": 1500},
                        {"acct": "beta", "cents": 2700},
                    ],
                )

    def test_structured_error_hierarchy_and_input_guards(self) -> None:
        with LinDb.open_memory() as db:
            with self.assertRaises(LinParseError) as parse_ctx:
                db.query("docs | == broken syntax")
            self.assertIsInstance(parse_ctx.exception, LinError)
            self.assertEqual(parse_ctx.exception.code, LIN_ERR_PARSE)
            self.assertIn("E_PARSE", parse_ctx.exception.message)

            with self.assertRaises(LinCheckError) as check_ctx:
                db.query("nonexistent_collection | take 5")
            self.assertIsInstance(check_ctx.exception, LinError)
            self.assertEqual(check_ctx.exception.code, LIN_ERR_CHECK)

            # Interior NUL byte guard
            with self.assertRaises(LinUtf8Error) as nul_ctx:
                db.query("docs\x00 | take 1")
            self.assertEqual(nul_ctx.exception.code, LIN_ERR_INVALID_UTF8)

            # Invalid UTF-8 bytes guard
            with self.assertRaises(LinUtf8Error) as utf8_ctx:
                db.execute(b"docs | \xff\xfe")
            self.assertEqual(utf8_ctx.exception.code, LIN_ERR_INVALID_UTF8)

            # Lone UTF-16 surrogate guard
            with self.assertRaises(LinUtf8Error):
                db.query("docs | title == \"\ud800\"")

    def test_wheel_matrix_and_pep427_wheel_packaging(self) -> None:
        report = validate_wheel_matrix(PROJECT_DIR)
        self.assertEqual(report["package"], "lin-py")
        self.assertEqual(report["version"], "1.0.0")
        self.assertEqual(tuple(report["platforms"]), REQUIRED_PLATFORMS)
        self.assertEqual(tuple(report["python_versions"]), REQUIRED_PYTHON_VERSIONS)
        self.assertEqual(report["wheel_count"], 24)

        with tempfile.TemporaryDirectory(prefix="lin-py-wheel-") as tmp:
            whl_path = build_wheel(tmp, project_dir=PROJECT_DIR)
            self.assertTrue(whl_path.is_file())
            verified = verify_wheel(whl_path)
            self.assertGreaterEqual(verified["verified_files"], 5)

            # Tampering with a file inside the wheel must fail RECORD verification
            tampered = Path(tmp) / ("tampered_" + whl_path.name)
            with zipfile.ZipFile(whl_path, "r") as zin, zipfile.ZipFile(
                tampered, "w", compression=zipfile.ZIP_DEFLATED
            ) as zout:
                for item in zin.infolist():
                    data = zin.read(item.filename)
                    if item.filename == "lin_py/__init__.py":
                        data = data + b"\n# tampered\n"
                    zout.writestr(item, data)

            with self.assertRaises(ValueError):
                verify_wheel(tampered)

    def test_thread_lock_concurrent_access_and_toml_fallback(self) -> None:
        import concurrent.futures
        from lin_py.wheel_builder import _parse_simple_toml, default_host_platform_tag

        parsed = _parse_simple_toml(
            (PROJECT_DIR / "pyproject.toml").read_text(encoding="utf-8")
        )
        self.assertEqual(parsed["project"]["name"], "lin-py")
        self.assertEqual(parsed["project"]["version"], "1.0.0")
        self.assertTrue(default_host_platform_tag())

        with LinDb.open_memory() as db:
            db.execute("col items { n: i64 }")
            db.execute("insert items { n: 7 }")
            with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
                futs = [pool.submit(db.query, "items | { n }") for _ in range(16)]
                for f in futs:
                    self.assertEqual(f.result(), [{"n": 7}])
        self.assertTrue(db.closed)


if __name__ == "__main__":
    unittest.main()
