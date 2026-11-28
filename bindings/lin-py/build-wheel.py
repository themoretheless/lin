#!/usr/bin/env python3
"""CLI tool to validate the `lin-py` wheel matrix and build/verify PEP 427 `.whl` artifacts."""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from lin_py.wheel_builder import build_wheel, validate_wheel_matrix, verify_wheel  # noqa: E402


def main() -> int:
    parser = argparse.ArgumentParser(description="Build and verify lin-py PEP 427 wheels")
    parser.add_argument("--out-dir", type=Path, default=ROOT / "dist", help="Output directory for .whl")
    parser.add_argument("--lib-path", type=Path, default=None, help="Path to compiled liblin_ffi")
    parser.add_argument("--platform-tag", type=str, default=None, help="Explicit PEP 427 platform tag")
    parser.add_argument("--check-matrix-only", action="store_true", help="Only validate wheel matrix")
    args = parser.parse_args()

    matrix_report = validate_wheel_matrix(ROOT)
    if args.check_matrix_only:
        print(json.dumps(matrix_report, indent=2))
        return 0

    wheel_path = build_wheel(
        args.out_dir,
        project_dir=ROOT,
        lib_path=args.lib_path,
        platform_tag=args.platform_tag,
    )
    verification = verify_wheel(wheel_path)
    print(
        json.dumps(
            {
                "status": "ok",
                "matrix_wheel_count": matrix_report["wheel_count"],
                "built_wheel": str(wheel_path),
                "verification": verification,
            },
            indent=2,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
