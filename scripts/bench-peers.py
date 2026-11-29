#!/usr/bin/env python3
"""Validated read API comparisons. See docs/benchmark-contract.md for scope."""
from __future__ import annotations

import argparse
import csv
import hashlib
import http.client
import importlib.metadata
import io
import json
import math
import os
import platform
import random
import statistics
import subprocess
import sys
import time
import urllib.parse
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ENGINES = ["lin", "sqlite", "duckdb", "postgres", "mysql", "mongo", "mssql", "kusto", "pandas"]
KUSTO_STREAM_MAX_BYTES = 4 * 1024 * 1024
CASES = ["point_get", "filter_eq", "text_substr", "materialize", "join_inner", "join_filter"]


def client_versions():
    versions = {}
    for package in ["pandas", "duckdb", "pymongo", "psycopg", "PyMySQL", "python-tds"]:
        try:
            versions[package] = importlib.metadata.version(package)
        except importlib.metadata.PackageNotFoundError:
            versions[package] = None
    return versions


def dataset(n):
    docs = [(f"d-{i}", f"bench://{i}", "rag" if i % 2 == 0 else "sys",
             f"doc {i} wal note" if i % 10 == 0 else f"doc {i} plain", f"body {i}") for i in range(n)]
    users = [(f"u-{i}", f"u{i}@bench.local") for i in range(max(1, n // 10))]
    orders = [(f"o-{i}", f"u-{i % len(users)}", i % 200) for i in range(n)]
    return docs, users, orders


def expected(data, case):
    docs, users, orders = data
    emails = dict(users)
    return {
        "point_get": lambda: [[docs[20][0], docs[20][3]]],
        "filter_eq": lambda: [[sum(d[2] == "rag" for d in docs)]],
        "text_substr": lambda: [[sum("wal" in d[3] for d in docs)]],
        "materialize": lambda: [[d[0], d[3]] for d in docs if d[2] == "rag"],
        "join_inner": lambda: [[o[0], emails[o[1]], o[2]] for o in orders],
        "join_filter": lambda: [[o[0], emails[o[1]], o[2]] for o in orders if o[2] > 100],
    }[case]()


def validate(got, want, engine, case):
    # Row order is not a query contract; duplicates, columns and values are.
    if sorted(map(tuple, got)) != sorted(map(tuple, want)):
        raise AssertionError(f"{engine}/{case}: result mismatch ({len(got)} vs {len(want)} rows)")


def shuffle_cases(cases, seed, repetition=0):
    ordered = list(cases)
    if seed is None or len(ordered) <= 1:
        return ordered
    rng = random.Random((int(seed) & 0xFFFFFFFFFFFFFFFF) + int(repetition))
    rng.shuffle(ordered)
    return ordered


def measure(fn, samples, target_ms):
    fn()  # warm query/cache/connection
    start = time.perf_counter_ns()
    fn()
    elapsed = max(1, time.perf_counter_ns() - start)
    iterations = max(1, min(10000, int(target_ms * 1e6 / elapsed)))
    timings = []
    for _ in range(samples):
        start = time.perf_counter_ns()
        for _ in range(iterations):
            fn()
        timings.append((time.perf_counter_ns() - start) / iterations)
    return timings, iterations


class Lin:
    def __init__(self, data, args, prefix):
        binary = Path(args.lin_binary)
        if not binary.is_file():
            raise RuntimeError("build worker: cargo build --release --example peer_bench")
        self.proc = subprocess.Popen([str(binary.resolve())], stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, text=True)
        try:
            self.version = self.ask({"rows": len(data[0])})["version"]
        except BaseException:
            self.close()
            raise

    def ask(self, request):
        self.proc.stdin.write(json.dumps(request) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError("Lin worker exited")
        return json.loads(line)

    def measure(self, case, samples, target_ms):
        source, fields = {
            "point_get": ('docs | id == "d-20" | { id, title }', ["id", "title"]),
            "filter_eq": ('docs | wing == "rag" | count', ["$count"]),
            "text_substr": ('docs | title ~ "wal" | count', ["$count"]),
            "materialize": ('docs | wing == "rag" | { id, title } | take all', ["id", "title"]),
            "join_inner": ('orders | join users on user_id | { id, users.email, total } | take all', ["id", "users.email", "total"]),
            "join_filter": ('orders | total > 100 | join users on user_id | { id, users.email, total } | take all', ["id", "users.email", "total"]),
        }[case]
        request = {"source": source, "fields": fields, "iterations": 1, "samples": 1}
        probe = self.ask(request)
        iterations = max(1, min(10000, int(target_ms * 1e6 / max(1, probe["samples_ns"][0]))))
        result = self.ask({**request, "iterations": iterations, "samples": samples})
        return result["samples_ns"], iterations, result["result"]

    def close(self):
        self.proc.stdin.close()
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        self.proc.stdout.close()


class Sql:
    def __init__(self, data, args, prefix, engine):
        self.engine = engine
        self.tables = [prefix + "_" + name for name in ["docs", "users", "orders"]]
        self.created = []
        if engine == "sqlite":
            import sqlite3
            self.conn = sqlite3.connect(":memory:")
            self.version = sqlite3.sqlite_version
        elif engine == "duckdb":
            import duckdb
            self.conn = duckdb.connect(":memory:")
            self.version = duckdb.__version__
        elif engine == "postgres":
            import psycopg
            self.conn = psycopg.connect(os.environ.get("LIN_BENCH_PG_URL", "postgresql://lin:lin@127.0.0.1:55432/lin"), connect_timeout=5, autocommit=True)
            self.version = str(self.conn.info.server_version)
        elif engine == "mysql":
            import pymysql
            url = urllib.parse.urlsplit(os.environ.get("LIN_BENCH_MYSQL_URL", "mysql://lin:lin@127.0.0.1:53306/lin"))
            self.conn = pymysql.connect(host=url.hostname, port=url.port or 3306,
                user=urllib.parse.unquote(url.username or ""), password=urllib.parse.unquote(url.password or ""),
                database=url.path.lstrip("/"), connect_timeout=5, autocommit=True)
            self.version = self.conn.get_server_info()
        else:
            host = os.environ.get("LIN_BENCH_MSSQL_HOST")
            if not host:
                raise RuntimeError("set LIN_BENCH_MSSQL_HOST/USER/PASSWORD/DATABASE (dedicated test server)")
            import pytds
            self.conn = pytds.connect(server=host, port=int(os.environ.get("LIN_BENCH_MSSQL_PORT", "1433")),
                user=os.environ["LIN_BENCH_MSSQL_USER"], password=os.environ["LIN_BENCH_MSSQL_PASSWORD"],
                database=os.environ["LIN_BENCH_MSSQL_DATABASE"], login_timeout=5, autocommit=True)
            self.version = "pending server version query"
        self.cursor = self.conn.cursor()
        try:
            if engine == "mssql":
                self.cursor.execute("SELECT CAST(SERVERPROPERTY('ProductVersion') AS VARCHAR(128))")
                self.version = self.cursor.fetchone()[0]
            schema = ["id VARCHAR(64) PRIMARY KEY, uri VARCHAR(128), wing VARCHAR(16), title VARCHAR(128), body VARCHAR(128)",
                      "id VARCHAR(64) PRIMARY KEY, email VARCHAR(128)",
                      "id VARCHAR(64) PRIMARY KEY, user_id VARCHAR(64), total BIGINT"]
            marker = "?" if engine in ["sqlite", "duckdb"] else "%s"
            for table, columns, rows in zip(self.tables, schema, data):
                self.cursor.execute(f"CREATE TABLE {table} ({columns})")
                self.created.append(table)
                self.cursor.executemany(f"INSERT INTO {table} VALUES ({','.join([marker] * len(rows[0]))})", rows)
            self.cursor.execute(f"CREATE INDEX {prefix}_wing ON {self.tables[0]} (wing)")
            self.conn.commit()
            d, u, o = self.tables
            self.queries = {
                "point_get": f"SELECT id,title FROM {d} WHERE id = 'd-20'",
                "filter_eq": f"SELECT COUNT(*) FROM {d} WHERE wing = 'rag'",
                "text_substr": f"SELECT COUNT(*) FROM {d} WHERE title LIKE '%wal%'",
                "materialize": f"SELECT id,title FROM {d} WHERE wing = 'rag'",
                "join_inner": f"SELECT o.id,u.email,o.total FROM {o} o INNER JOIN {u} u ON o.user_id=u.id",
                "join_filter": f"SELECT o.id,u.email,o.total FROM {o} o INNER JOIN {u} u ON o.user_id=u.id WHERE o.total>100",
            }
            if engine == "duckdb":
                for case, query in self.queries.items():
                    self.cursor.execute(f"PREPARE {case} AS {query}")
                self.queries = {case: f"EXECUTE {case}" for case in self.queries}
        except BaseException:
            self.close()
            raise

    def query(self, case):
        if self.engine == "postgres":
            self.cursor.execute(self.queries[case], prepare=True)
        else:
            self.cursor.execute(self.queries[case])
        return [list(row) for row in self.cursor.fetchall()]

    def close(self):
        try:
            for table in reversed(self.created):
                self.cursor.execute(f"DROP TABLE {table}")
            self.conn.commit()
        finally:
            self.cursor.close()
            self.conn.close()


class Pandas:
    def __init__(self, data, args, prefix):
        import pandas as pd
        self.version = pd.__version__
        self.docs = pd.DataFrame(data[0], columns=["id", "uri", "wing", "title", "body"])
        self.by_id = self.docs.set_index("id")
        self.users = pd.DataFrame(data[1], columns=["user_id", "email"])
        self.orders = pd.DataFrame(data[2], columns=["id", "user_id", "total"])

    def query(self, case):
        if case == "point_get":
            return [["d-20", self.by_id.at["d-20", "title"]]]
        if case == "filter_eq":
            return [[int((self.docs.wing == "rag").sum())]]
        if case == "text_substr":
            return [[int(self.docs.title.str.contains("wal", regex=False).sum())]]
        if case == "materialize":
            frame = self.docs.loc[self.docs.wing == "rag", ["id", "title"]]
        else:
            orders = self.orders if case == "join_inner" else self.orders[self.orders.total > 100]
            frame = orders.merge(self.users, on="user_id", how="inner")[["id", "email", "total"]]
        return [list(row) for row in frame.itertuples(index=False, name=None)]

    def close(self):
        pass


class Mongo:
    def __init__(self, data, args, prefix):
        from pymongo import MongoClient
        self.client = MongoClient(os.environ.get("LIN_BENCH_MONGO_URL", "mongodb://127.0.0.1:27027"), serverSelectionTimeoutMS=5000)
        self.db = self.client[prefix]
        try:
            self.version = self.client.server_info()["version"]
            for name, rows, columns in zip(["docs", "users", "orders"], data,
                    [["id", "uri", "wing", "title", "body"], ["id", "email"], ["id", "user_id", "total"]]):
                self.db[name].insert_many([dict(zip(columns, row)) for row in rows])
                self.db[name].create_index("id", unique=True)
            self.db.docs.create_index("wing")
        except BaseException:
            self.close()
            raise

    def query(self, case):
        if case == "point_get":
            row = self.db.docs.find_one({"id": "d-20"}, {"_id": 0, "id": 1, "title": 1})
            return [[row["id"], row["title"]]]
        if case == "filter_eq":
            return [[self.db.docs.count_documents({"wing": "rag"})]]
        if case == "text_substr":
            return [[self.db.docs.count_documents({"title": {"$regex": "wal"}})]]
        if case == "materialize":
            return [[r["id"], r["title"]] for r in self.db.docs.find({"wing": "rag"}, {"_id": 0, "id": 1, "title": 1})]
        pipeline = [] if case == "join_inner" else [{"$match": {"total": {"$gt": 100}}}]
        pipeline += [{"$lookup": {"from": "users", "localField": "user_id", "foreignField": "id", "as": "user"}},
                     {"$unwind": "$user"}, {"$project": {"_id": 0, "id": 1, "email": "$user.email", "total": 1}}]
        return [[r["id"], r["email"], r["total"]] for r in self.db.orders.aggregate(pipeline)]

    def close(self):
        try:
            self.client.drop_database(self.db.name)
        finally:
            self.client.close()


class NativeInsert(Lin):
    """Fresh fixtures; real native write plus exact readback on every sample."""
    def __init__(self, data, args, prefix, engine):
        self.engine = engine
        self.proc = None
        self.pg_conn = None
        self.mysql_conn = None
        self.mssql_conn = None
        self.kusto_peer = None
        self.prefix = prefix
        self.client = None
        self.db = None
        self.owns_database = False
        self.timestamp = args.native_timestamp_ms
        self.want = [[d[0], d[1], d[2], d[3], self.timestamp, d[4]] for d in data[0]]
        self.contract = {"schema": "id/uri/wing/title/ts/body; unique id and uri; wing+ts index",
                         "fixture": "fresh per sample; schema/index/prepare/validation/drop excluded",
                         "durability": "native memory API comparison; no disk durability equivalence"}
        try:
            if engine == "lin":
                binary = Path(args.lin_binary).resolve()
                self.proc = subprocess.Popen([str(binary)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
                self.version = self.ask({"worker_version": True})["version"]
                self.contract.update({"api": "Rust prepared run; default embedding and FTS", "storage": "Db::empty"})
            elif engine == "kusto":
                peer = object.__new__(Kusto)
                peer.connect()
                self.kusto_peer = peer
                self.version = peer.execute(".show version", management=True)
                database = "[" + json.dumps(peer.database) + "]"
                policy = peer.execute(f".show database {database} policy streamingingestion", management=True)
                self.stream_chunks = []
                chunk = bytearray()
                row_buffer = io.StringIO(newline="")
                writer = csv.writer(row_buffer, lineterminator="\n", quoting=csv.QUOTE_ALL)
                for row in self.want:
                    row_buffer.seek(0)
                    row_buffer.truncate(0)
                    writer.writerow(row)
                    encoded = row_buffer.getvalue().encode("utf-8")
                    if len(encoded) > KUSTO_STREAM_MAX_BYTES:
                        raise RuntimeError("Kusto single CSV row exceeds streaming byte limit")
                    if chunk and len(chunk) + len(encoded) > KUSTO_STREAM_MAX_BYTES:
                        self.stream_chunks.append(bytes(chunk))
                        chunk.clear()
                    chunk.extend(encoded)
                if chunk:
                    self.stream_chunks.append(bytes(chunk))
                self.contract.update({"api": "Kusto REST streaming ingestion plus full row visibility", "schema": "id/uri/wing/title/ts:long/body; unique fixture values but no SQL uniqueness constraints", "storage": "configured service; default Kusto indexing", "atomicity": "one or more streaming requests; no cross-request transaction", "requests_per_sample": len(self.stream_chunks), "request_byte_limit": KUSTO_STREAM_MAX_BYTES, "timed_visibility_poll_ms": 10, "streaming_policy": policy, "policy_changed_by_adapter": False})
            elif engine == "mssql":
                import pytds
                from pytds import tds_base, tds_types
                host = os.environ.get("LIN_BENCH_MSSQL_HOST")
                if not host:
                    raise RuntimeError("set LIN_BENCH_MSSQL_HOST/USER/PASSWORD/DATABASE (dedicated test server)")
                self.mssql_conn = pytds.connect(server=host, port=int(os.environ.get("LIN_BENCH_MSSQL_PORT", "1433")),
                    user=os.environ["LIN_BENCH_MSSQL_USER"], password=os.environ["LIN_BENCH_MSSQL_PASSWORD"],
                    database=os.environ["LIN_BENCH_MSSQL_DATABASE"], login_timeout=5, timeout=60, autocommit=True)
                self.mssql_columns = [tds_base.Column(name=name, type=kind, flags=0 if name == "id" else tds_base.Column.fNullable)
                    for name, kind in [("id", tds_types.NVarCharType(64)), ("uri", tds_types.NVarCharType(128)),
                        ("wing", tds_types.NVarCharType(16)), ("title", tds_types.NVarCharType(128)),
                        ("ts", tds_types.BigIntType()), ("body", tds_types.NVarCharType(128))]]
                with self.mssql_conn.cursor() as cursor:
                    cursor.execute("SELECT CAST(SERVERPROPERTY('ProductVersion') AS VARCHAR(128))")
                    self.version = cursor.fetchone()[0]
                    cursor.execute("SELECT recovery_model_desc, delayed_durability_desc FROM sys.databases WHERE database_id = DB_ID()")
                    recovery, delayed = cursor.fetchone()
                    cursor.execute("SET XACT_ABORT ON")
                self.contract.update({"api": "PyTDS typed bulk copy plus explicit transaction commit", "storage": "configured dedicated SQL Server", "atomicity": "one transaction per sample", "recovery_model": recovery, "delayed_durability": delayed, "collation": "server/database defaults; no cross-engine collation equivalence"})
            elif engine == "mysql":
                import pymysql
                url = urllib.parse.urlsplit(os.environ.get("LIN_BENCH_MYSQL_URL", "mysql://lin:lin@127.0.0.1:53306/lin"))
                self.mysql_conn = pymysql.connect(host=url.hostname, port=url.port or 3306,
                    user=urllib.parse.unquote(url.username or ""), password=urllib.parse.unquote(url.password or ""),
                    database=url.path.lstrip("/"), connect_timeout=5, autocommit=True, charset="utf8mb4")
                self.version = self.mysql_conn.get_server_info()
                with self.mysql_conn.cursor() as cursor:
                    cursor.execute("SELECT @@innodb_flush_log_at_trx_commit, @@sync_binlog")
                    flush, binlog = cursor.fetchone()
                self.contract.update({"api": "PyMySQL executemany multi-row INSERT plus transaction commit", "storage": "configured dedicated server", "atomicity": "one transaction per sample", "innodb_flush_log_at_trx_commit": flush, "sync_binlog": binlog})
            elif engine == "postgres":
                import psycopg
                self.pg_conn = psycopg.connect(os.environ.get("LIN_BENCH_PG_URL", "postgresql://lin:lin@127.0.0.1:55432/lin"), connect_timeout=5, autocommit=True)
                self.version = str(self.pg_conn.info.server_version)
                stream = io.StringIO(newline="")
                csv.writer(stream, quoting=csv.QUOTE_ALL).writerows(self.want)
                self.copy_bytes = stream.getvalue().encode("utf-8")
                self.contract.update({"api": "Psycopg COPY CSV block plus transaction commit", "storage": "configured dedicated server", "atomicity": "one transaction per sample", "synchronous_commit": self.pg_conn.execute("SHOW synchronous_commit").fetchone()[0]})
            elif engine == "duckdb":
                import duckdb
                import pandas as pd
                self.version = duckdb.__version__
                self.frame = pd.DataFrame(self.want, columns=["id", "uri", "wing", "title", "ts", "body"])
                self.contract.update({"api": "DuckDB prepared INSERT SELECT from registered pandas DataFrame plus commit", "storage": ":memory:", "atomicity": "one transaction per sample"})
            elif engine == "sqlite":
                import sqlite3
                self.version = sqlite3.sqlite_version
                self.contract.update({"api": "Python sqlite3 executemany plus transaction commit", "storage": ":memory:", "atomicity": "one transaction per sample"})
            elif engine == "mongo":
                from pymongo import MongoClient
                from pymongo.write_concern import WriteConcern
                self.client = MongoClient(os.environ.get("LIN_BENCH_MONGO_URL", "mongodb://127.0.0.1:27027"), serverSelectionTimeoutMS=5000)
                self.version = self.client.server_info()["version"]
                if prefix in self.client.list_database_names():
                    raise RuntimeError("refuse existing Mongo fixture database")
                self.db = self.client[prefix]
                self.db.create_collection("__linbench_owner")
                self.owns_database = True
                self.concern = WriteConcern(w=1, j=False)
                self.contract.update({"api": "PyMongo ordered insert_many; id maps to native _id", "write_concern": self.concern.document})
            else:
                raise RuntimeError("native insert is not implemented for " + engine)
        except BaseException:
            self.close()
            raise

    def measure_insert(self, samples):
        if self.engine == "lin":
            result = self.ask({"insert_rows": len(self.want), "samples": samples, "timestamp_ms": self.timestamp})
            validate(result["result"], self.want, self.engine, "insert_native")
            for key in ["statement_rows_limit", "statements"]:
                if key in result:
                    self.contract[key] = result[key]
            if "api" in result:
                self.contract["execution_path"] = result["api"]
            return result["samples_ns"], 1, result["result"]
        if self.engine == "kusto":
            timings = []
            got = None
            for sample in range(samples):
                table = self.prefix + "_docs_" + str(sample)
                created = False
                try:
                    self.kusto_peer.create_empty_table(table, "id:string,uri:string,wing:string,title:string,ts:long,body:string")
                    created = True
                    start = time.perf_counter_ns()
                    for payload in self.stream_chunks:
                        self.kusto_peer.stream_ingest(table, payload)
                    deadline = time.monotonic() + 60
                    while True:
                        count = self.kusto_peer.execute(f"{table} | count")
                        if (not isinstance(count, list) or len(count) != 1 or len(count[0]) != 1
                                or type(count[0][0]) is not int or not 0 <= count[0][0] <= len(self.want)):
                            raise RuntimeError("Kusto ingestion returned invalid row count")
                        if count[0][0] == len(self.want):
                            break
                        if time.monotonic() >= deadline:
                            raise RuntimeError("Kusto streaming visibility timeout")
                        time.sleep(0.01)
                    timings.append(time.perf_counter_ns() - start)
                    got = self.kusto_peer.execute(f"{table} | project id,uri,wing,title,ts,body")
                    validate(got, self.want, self.engine, "insert_native")
                finally:
                    if created:
                        self.kusto_peer.execute(f".drop table {table} ifexists", management=True)
                        self.kusto_peer.created.remove(table)
            return timings, 1, got
        if self.engine == "mssql":
            from pytds.tds_base import tds_quote_id
            timings = []
            got = None
            for sample in range(samples):
                table = self.prefix + "_docs_" + str(sample)
                if len(table) > 128:
                    raise RuntimeError("SQL Server fixture identifier exceeds 128 characters")
                name = "[dbo]." + tds_quote_id(table)
                created = False
                with self.mssql_conn.cursor() as cursor:
                    try:
                        cursor.execute(f"CREATE TABLE {name} (id NVARCHAR(64) PRIMARY KEY, uri NVARCHAR(128) UNIQUE, wing NVARCHAR(16), title NVARCHAR(128), ts BIGINT, body NVARCHAR(128))")
                        created = True
                        cursor.execute(f"CREATE INDEX [docs_wing_ts] ON {name} (wing, ts)")
                        start = time.perf_counter_ns()
                        cursor.execute("BEGIN TRANSACTION")
                        cursor.copy_to(table_or_view=table, schema="dbo", columns=self.mssql_columns,
                            data=self.want, check_constraints=True, fire_triggers=True, keep_nulls=True)
                        cursor.execute("COMMIT TRANSACTION")
                        timings.append(time.perf_counter_ns() - start)
                        cursor.execute(f"SELECT id, uri, wing, title, ts, body FROM {name}")
                        got = [list(row) for row in cursor.fetchall()]
                        validate(got, self.want, self.engine, "insert_native")
                    finally:
                        if created:
                            try:
                                cursor.execute("IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION")
                            finally:
                                cursor.execute(f"DROP TABLE {name}")
            return timings, 1, got
        if self.engine == "mysql":
            timings = []
            got = None
            for sample in range(samples):
                name = "`" + (self.prefix + "_docs_" + str(sample)).replace("`", "``") + "`"
                created = False
                with self.mysql_conn.cursor() as cursor:
                    try:
                        cursor.execute(f"CREATE TABLE {name} (id VARCHAR(255) PRIMARY KEY, uri VARCHAR(512) UNIQUE, wing VARCHAR(64), title TEXT, ts BIGINT, body TEXT, INDEX docs_wing_ts (wing, ts)) ENGINE=InnoDB")
                        created = True
                        insert_sql = f"INSERT INTO {name} (id, uri, wing, title, ts, body) VALUES (%s, %s, %s, %s, %s, %s)"
                        start = time.perf_counter_ns()
                        self.mysql_conn.begin()
                        cursor.executemany(insert_sql, self.want)
                        self.mysql_conn.commit()
                        timings.append(time.perf_counter_ns() - start)
                        cursor.execute(f"SELECT id, uri, wing, title, ts, body FROM {name}")
                        got = [list(row) for row in cursor.fetchall()]
                        validate(got, self.want, self.engine, "insert_native")
                    finally:
                        if created:
                            self.mysql_conn.rollback()
                            cursor.execute(f"DROP TABLE {name}")
            return timings, 1, got
        if self.engine == "postgres":
            from psycopg import sql
            timings = []
            got = None
            for sample in range(samples):
                name = sql.Identifier(self.prefix + "_docs_" + str(sample))
                created = False
                with self.pg_conn.cursor() as cursor:
                    try:
                        cursor.execute(sql.SQL("CREATE TABLE {} (id TEXT PRIMARY KEY, uri TEXT UNIQUE, wing TEXT, title TEXT, ts BIGINT, body TEXT)").format(name))
                        created = True
                        cursor.execute(sql.SQL("CREATE INDEX ON {} (wing, ts)").format(name))
                        copy_sql = sql.SQL("COPY {} (id, uri, wing, title, ts, body) FROM STDIN WITH (FORMAT CSV)").format(name)
                        start = time.perf_counter_ns()
                        with self.pg_conn.transaction():
                            with cursor.copy(copy_sql) as copy:
                                copy.write(self.copy_bytes)
                        timings.append(time.perf_counter_ns() - start)
                        cursor.execute(sql.SQL("SELECT id, uri, wing, title, ts, body FROM {}").format(name))
                        got = [list(row) for row in cursor.fetchall()]
                        validate(got, self.want, self.engine, "insert_native")
                    finally:
                        if created:
                            cursor.execute(sql.SQL("DROP TABLE {}").format(name))
            return timings, 1, got
        if self.engine == "duckdb":
            import duckdb
            timings = []
            got = None
            for _ in range(samples):
                conn = duckdb.connect(":memory:")
                try:
                    conn.execute("CREATE TABLE docs (id VARCHAR PRIMARY KEY, uri VARCHAR UNIQUE, wing VARCHAR, title VARCHAR, ts BIGINT, body VARCHAR)")
                    conn.execute("CREATE INDEX docs_wing_ts ON docs(wing, ts)")
                    conn.register("input_docs", self.frame)
                    conn.execute("PREPARE insert_docs AS INSERT INTO docs SELECT id, uri, wing, title, ts, body FROM input_docs")
                    start = time.perf_counter_ns()
                    conn.execute("BEGIN TRANSACTION")
                    conn.execute("EXECUTE insert_docs")
                    conn.commit()
                    timings.append(time.perf_counter_ns() - start)
                    got = [list(row) for row in conn.execute("SELECT id, uri, wing, title, ts, body FROM docs").fetchall()]
                    validate(got, self.want, self.engine, "insert_native")
                finally:
                    conn.close()
            return timings, 1, got
        if self.engine == "sqlite":
            import sqlite3
            timings = []
            got = None
            for _ in range(samples):
                conn = sqlite3.connect(":memory:")
                try:
                    conn.execute("CREATE TABLE docs (id TEXT PRIMARY KEY, uri TEXT UNIQUE, wing TEXT, title TEXT, ts INTEGER, body TEXT)")
                    conn.execute("CREATE INDEX docs_wing_ts ON docs(wing, ts)")
                    cursor = conn.cursor()
                    start = time.perf_counter_ns()
                    cursor.executemany("INSERT INTO docs VALUES (?, ?, ?, ?, ?, ?)", self.want)
                    conn.commit()
                    timings.append(time.perf_counter_ns() - start)
                    got = [list(row) for row in conn.execute("SELECT id, uri, wing, title, ts, body FROM docs")]
                    validate(got, self.want, self.engine, "insert_native")
                finally:
                    conn.close()
            return timings, 1, got
        timings = []
        docs = [dict(zip(["_id", "uri", "wing", "title", "ts", "body"], row)) for row in self.want]
        got = None
        for sample in range(samples):
            name = "docs_" + str(sample)
            created = False
            try:
                collection = self.db.create_collection(name, write_concern=self.concern)
                created = True
                collection.create_index("uri", unique=True)
                collection.create_index([("wing", 1), ("ts", 1)])
                start = time.perf_counter_ns()
                result = collection.insert_many(docs, ordered=True)
                timings.append(time.perf_counter_ns() - start)
                if not result.acknowledged or len(result.inserted_ids) != len(self.want):
                    raise RuntimeError("Mongo insert acknowledgement/count mismatch")
                got = [[d[k] for k in ["_id", "uri", "wing", "title", "ts", "body"]] for d in collection.find({})]
                validate(got, self.want, self.engine, "insert_native")
            finally:
                if created:
                    self.db.drop_collection(name)
        return timings, 1, got

    def close(self):
        if self.kusto_peer is not None:
            try:
                self.kusto_peer.close()
            finally:
                self.kusto_peer = None
        if self.mssql_conn is not None:
            self.mssql_conn.close()
            self.mssql_conn = None
        if self.mysql_conn is not None:
            self.mysql_conn.close()
            self.mysql_conn = None
        if self.pg_conn is not None:
            self.pg_conn.close()
            self.pg_conn = None
        if self.proc is not None:
            super().close()
            self.proc = None
        if self.client is not None:
            try:
                if self.db is not None and self.owns_database:
                    self.client.drop_database(self.db.name)
            finally:
                self.client.close()
                self.client = None


class Kusto:
    def connect(self):
        self.endpoint = os.environ.get("LIN_BENCH_KUSTO_URL")
        self.database = os.environ.get("LIN_BENCH_KUSTO_DATABASE")
        if not self.endpoint or not self.database:
            raise RuntimeError("set LIN_BENCH_KUSTO_URL/DATABASE and optionally TOKEN (dedicated test database)")
        url = urllib.parse.urlsplit(self.endpoint)
        if url.scheme not in ["http", "https"] or not url.hostname:
            raise RuntimeError("Kusto endpoint must be an HTTP(S) URL")
        if url.scheme == "http" and os.environ.get("LIN_BENCH_KUSTO_TOKEN") and url.hostname not in ["localhost", "127.0.0.1", "::1"]:
            raise RuntimeError("remote authenticated Kusto requires HTTPS")
        connection = http.client.HTTPSConnection if url.scheme == "https" else http.client.HTTPConnection
        self.connection = connection(url.hostname, port=url.port, timeout=60)
        self.base_path = url.path.rstrip("/")
        self.created = []

    def __init__(self, data, args, prefix):
        self.connect()
        self.tables = [prefix + "_" + name for name in ["docs", "users", "orders"]]
        try:
            self.version = self.execute(".show version", management=True)
            for table, columns, rows in zip(self.tables,
                    ["id:string,uri:string,wing:string,title:string,body:string", "id:string,email:string", "id:string,user_id:string,total:long"], data):
                self.create_empty_table(table, columns)
                for start in range(0, len(rows), 1000):
                    buf = io.StringIO()
                    csv.writer(buf, lineterminator="\n").writerows(rows[start:start+1000])
                    self.execute(f".ingest inline into table {table} <|\n{buf.getvalue()}", management=True)
                deadline = time.monotonic() + 60
                while self.execute(f"{table} | count") != [[len(rows)]]:
                    if time.monotonic() >= deadline:
                        raise RuntimeError("Kusto ingest visibility timeout")
                    time.sleep(0.25)
            d, u, o = self.tables
            self.queries = {
                "point_get": f'{d} | where id == "d-20" | project id,title',
                "filter_eq": f'{d} | where wing == "rag" | count',
                "text_substr": f'{d} | where title contains_cs "wal" | count',
                "materialize": f'{d} | where wing == "rag" | project id,title',
                "join_inner": f'{o} | join kind=inner ({u}) on $left.user_id == $right.id | project id,email,total',
                "join_filter": f'{o} | where total>100 | join kind=inner ({u}) on $left.user_id == $right.id | project id,email,total',
            }
        except BaseException:
            self.close()
            raise

    def execute(self, query, management=False):
        token = os.environ.get("LIN_BENCH_KUSTO_TOKEN")
        headers = {"Content-Type": "application/json; charset=utf-8", "Accept": "application/json"}
        if token:
            headers["Authorization"] = "Bearer " + token
        body = json.dumps({"db": self.database, "csl": query, "properties": json.dumps({"Options": {"query_results_cache_max_age": "00:00:00", "notruncation": True}})}).encode()
        self.connection.request("POST", self.base_path + ("/v1/rest/mgmt" if management else "/v1/rest/query"), body, headers)
        response = self.connection.getresponse()
        raw = response.read()
        if response.status != 200:
            raise RuntimeError(f"Kusto HTTP status {response.status}")
        result = json.loads(raw)
        if "error" in result:
            raise RuntimeError("Kusto command/query failed")
        tables = result.get("Tables", [])
        for table in tables:
            if table.get("TableName") == "QueryStatus":
                columns = [column["ColumnName"] for column in table.get("Columns", [])]
                severity = columns.index("Severity")
                code = columns.index("StatusCode")
                if any(row[severity] <= 2 or row[code] != 0 for row in table.get("Rows", [])):
                    raise RuntimeError("Kusto query status reported an error")
        if not tables:
            raise RuntimeError("Kusto returned no result tables")
        primary = next((table for table in tables if table.get("TableName") == "PrimaryResult"), tables[0] if tables else {})
        return primary.get("Rows", [])

    def create_empty_table(self, table, columns):
        # Unlike .create table, .set rejects existing names. An acknowledged
        # empty datatable command establishes ownership without a check/create race.
        self.execute(f".set {table} <| datatable({columns})[]", management=True)
        self.created.append(table)

    def stream_ingest(self, table, payload):
        if not payload or len(payload) > KUSTO_STREAM_MAX_BYTES:
            raise RuntimeError("Kusto streaming payload outside configured byte bounds")
        path = self.base_path + "/v1/rest/ingest/" + urllib.parse.quote(self.database, safe="") + "/" + urllib.parse.quote(table, safe="") + "?streamFormat=Csv"
        headers = {"Content-Type": "application/octet-stream", "Accept": "application/json"}
        token = os.environ.get("LIN_BENCH_KUSTO_TOKEN")
        if token:
            headers["Authorization"] = "Bearer " + token
        self.connection.request("POST", path, payload, headers)
        response = self.connection.getresponse()
        raw = response.read()
        if response.status != 200:
            raise RuntimeError(f"Kusto streaming HTTP status {response.status}")
        # A transport acknowledgement is insufficient: the caller must still
        # wait for row visibility and validate every projected value.
        if raw:
            result = json.loads(raw)
            if not isinstance(result, dict) or "error" in result:
                raise RuntimeError("Kusto streaming response reported an error")
            for table_result in result.get("Tables", []):
                if table_result.get("TableName") == "QueryStatus":
                    columns = [c["ColumnName"] for c in table_result.get("Columns", [])]
                    severity, code = columns.index("Severity"), columns.index("StatusCode")
                    if any(row[severity] <= 2 or row[code] != 0 for row in table_result.get("Rows", [])):
                        raise RuntimeError("Kusto streaming response reported an error")

    def query(self, case):
        return self.execute(self.queries[case])

    def close(self):
        first_error = None
        try:
            for table in reversed(self.created):
                try:
                    self.execute(f".drop table {table} ifexists", management=True)
                except Exception as error:
                    # One failed drop must not strand the remaining owned fixtures.
                    if first_error is None:
                        first_error = error
        finally:
            self.connection.close()
        if first_error is not None:
            raise first_error


def report(data):
    native = data["cases"] == ["insert_native"]
    title = "# Validated native insert API benchmark" if native else "# Validated read API benchmark"
    lines = [title, "", f"Rows: {data['rows']}; process repetitions: {data['repeats']}; host: {data['host']}", "",
             ("Fresh fixture per sample; schema/index/preparation, exact readback, drop and Lin JSON IPC excluded. Writes store the same six common fields." if native else "Setup, validation and Lin JSON IPC excluded. Queries return the same materialized columns/values."),
             "Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.",
             "Medians are batch averages, not individual latency percentiles. Each process is aggregated first.", "",
             "| Case | Engine | Median µs/op | Peer / Lin | Status |", "|---|---|---:|---:|---|"]
    for case in data["cases"]:
        lin = data["medians_ns"].get(f"{case}/lin")
        for engine in data["engines"]:
            value = data["medians_ns"].get(f"{case}/{engine}")
            if value is not None:
                ratio = value / lin if lin else None
                lines.append(f"| {case} | {engine} | {value / 1000:.3f} | {ratio:.2f}× | validated |" if ratio else f"| {case} | {engine} | {value / 1000:.3f} | — | validated |")
            else:
                lines.append(f"| {case} | {engine} | — | — | unavailable/error |")
    if data.get("native_contracts"):
        lines += ["", "Native contracts: " + json.dumps(data["native_contracts"], sort_keys=True)]
    lines += ["", "Versions: " + json.dumps(data["versions"], sort_keys=True), "", "Missing/failed peers are never counted as wins."]
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--engines", nargs="+", choices=ENGINES, default=ENGINES)
    parser.add_argument("--cases", nargs="+", choices=CASES + ["insert_native"], default=CASES)
    parser.add_argument("--rows", type=int, default=10000)
    parser.add_argument("--samples", type=int, default=8)
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--sample-ms", type=float, default=5)
    parser.add_argument("--lin-binary", default=str(ROOT / "target/release/examples/peer_bench"))
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--shuffle-seed", type=int, default=None, help="deterministic seed to shuffle case execution order")
    parser.add_argument("--require-wins", action="store_true", help="fail if any measured peer beats Lin")
    args = parser.parse_args()
    if args.rows <= 20 or min(args.samples, args.repeats, args.sample_ms) <= 0:
        parser.error("rows must exceed 20; samples/repeats/sample-ms must be positive")
    if "insert_native" in args.cases and args.cases != ["insert_native"]:
        parser.error("run insert_native separately from read cases")
    args.native_timestamp_ms = time.time_ns() // 1_000_000
    args.output.mkdir(parents=True, exist_ok=False)

    lin_binary_path = Path(args.lin_binary)
    lin_binary_info = {}
    if lin_binary_path.is_file():
        lin_binary_info = {
            "path": str(lin_binary_path),
            "size_bytes": lin_binary_path.stat().st_size,
            "mtime": lin_binary_path.stat().st_mtime,
            "sha256": hashlib.sha256(lin_binary_path.read_bytes()).hexdigest(),
        }
    git_commit = None
    git_status_before = None
    try:
        git_commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
        git_status_before = subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT, text=True).strip()
    except Exception:
        pass

    run = {"rows": args.rows, "repeats": args.repeats, "samples": args.samples,
           "host": platform.platform(), "engines": args.engines, "cases": args.cases,
           "shuffle_seed": args.shuffle_seed, "case_execution_order": {},
           "observations": [], "errors": [], "versions": {}, "medians_ns": {},
           "python": sys.version, "clients": client_versions(),
           "lin_binary_info": lin_binary_info,
           "git_commit": git_commit,
           "git_status_before": git_status_before}
    if args.repeats > 1:
        for repetition in range(args.repeats):
            order = args.engines[repetition % len(args.engines):] + args.engines[:repetition % len(args.engines)]
            child_out = args.output / f"process-{repetition+1}"
            command = [sys.executable, str(Path(__file__).resolve()), "--engines", *order,
                       "--cases", *args.cases, "--rows", str(args.rows), "--samples", str(args.samples),
                       "--sample-ms", str(args.sample_ms), "--repeats", "1",
                       "--lin-binary", args.lin_binary, "--output", str(child_out)]
            if args.shuffle_seed is not None:
                command.extend(["--shuffle-seed", str(args.shuffle_seed + repetition)])
            print(f"Independent process {repetition+1}/{args.repeats}", flush=True)
            completed = subprocess.run(command, check=False)
            child_json = child_out / "run.json"
            if not child_json.is_file():
                run["errors"].append({"repetition": repetition, "reason": "worker failed before report"})
                continue
            child = json.loads(child_json.read_text())
            if child.get("case_execution_order"):
                run["case_execution_order"][f"rep_{repetition}"] = child["case_execution_order"].get("rep_0", list(args.cases))
            for observation in child["observations"]:
                run["observations"].append({**observation, "repetition": repetition})
            for error in child["errors"]:
                run["errors"].append({**error, "repetition": repetition})
            if completed.returncode not in [0, 2]:
                run["errors"].append({"repetition": repetition, "reason": "worker exit " + str(completed.returncode)})
            run["versions"].update(child["versions"])
            run.setdefault("native_contracts", {}).update(child.get("native_contracts", {}))
            (args.output / "run.json").write_text(json.dumps(run, indent=2) + "\n")
        return finish(args, run)
    data = dataset(args.rows)
    for repetition in range(args.repeats):
        # Rotate engine order across independent worker/connection repetitions.
        order = args.engines[repetition % len(args.engines):] + args.engines[:repetition % len(args.engines)]
        case_order = shuffle_cases(args.cases, args.shuffle_seed, repetition)
        run["case_execution_order"][f"rep_{repetition}"] = case_order
        for engine in order:
            peer = None
            try:
                prefix = "linbench_" + uuid.uuid4().hex[:16]
                if args.cases == ["insert_native"]:
                    peer = NativeInsert(data, args, prefix, engine)
                    run.setdefault("native_contracts", {})[engine] = peer.contract
                elif engine == "lin":
                    peer = Lin(data, args, prefix)
                elif engine in ["sqlite", "duckdb", "postgres", "mysql", "mssql"]:
                    peer = Sql(data, args, prefix, engine)
                else:
                    peer = {"pandas": Pandas, "mongo": Mongo, "kusto": Kusto}[engine](data, args, prefix)
                run["versions"][engine] = peer.version
                for case in case_order:
                    want = peer.want if case == "insert_native" else expected(data, case)
                    if case == "insert_native":
                        values, iterations, got = peer.measure_insert(args.samples)
                    elif engine == "lin":
                        values, iterations, got = peer.measure(case, args.samples, args.sample_ms)
                    else:
                        validate(peer.query(case), want, engine, case)
                        values, iterations = measure(lambda: peer.query(case), args.samples, args.sample_ms)
                        got = peer.query(case)
                    validate(got, want, engine, case)
                    run["observations"].append({"case": f"{case}/{engine}", "repetition": repetition,
                        "iterations": iterations, "samples_ns": values, "validated_rows": len(want)})
                    print(f"{repetition+1}/{args.repeats} {case}/{engine}: {statistics.median(values)/1000:.3f} µs", flush=True)
            except Exception as error:
                # Driver exception strings may contain connection credentials: keep only type.
                reason = str(error) if type(error) is RuntimeError else type(error).__name__
                run["errors"].append({"engine": engine, "repetition": repetition, "reason": reason})
                print(f"{engine}: unavailable/failed ({type(error).__name__})", file=sys.stderr, flush=True)
            finally:
                if peer is not None:
                    try:
                        peer.close()
                    except Exception as error:
                        run["errors"].append({"engine": engine, "repetition": repetition, "reason": "cleanup: " + type(error).__name__})
            (args.output / "run.json").write_text(json.dumps(run, indent=2) + "\n")
    return finish(args, run)


def finish(args, run):
    # Derive completion from observations, never from cached medians.
    run["medians_ns"] = {}
    for case in args.cases:
        for engine in args.engines:
            rows = [o for o in run["observations"] if o["case"] == f"{case}/{engine}"]
            if len(rows) == args.repeats and args.repeats > 0:
                valid = (
                    all(type(o.get("repetition")) is int for o in rows)
                    and {o["repetition"] for o in rows} == set(range(args.repeats))
                    and all(o.get("samples_ns") and all(
                        type(value) in (int, float) and math.isfinite(value) and value > 0
                        for value in o["samples_ns"]
                    ) for o in rows)
                )
                if not valid:
                    run["errors"].append({"engine": engine, "case": case, "reason": "invalid process repetitions or timing samples"})
                    continue
                run["medians_ns"][f"{case}/{engine}"] = statistics.median(statistics.median(o["samples_ns"]) for o in rows)
    complete = len(run["medians_ns"]) == len(args.cases) * len(args.engines) and not run["errors"]
    run["status"] = "complete" if complete else "incomplete"
    try:
        git_status_after = subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT, text=True).strip()
        run["git_status_after"] = git_status_after
        run["source_drift"] = (git_status_after != run.get("git_status_before", ""))
    except Exception:
        run["source_drift"] = False
    (args.output / "run.json").write_text(json.dumps(run, indent=2) + "\n")
    (args.output / "report.md").write_text(report(run))
    if not complete:
        return 2
    if args.require_wins:
        for case in args.cases:
            lin = run["medians_ns"].get(f"{case}/lin")
            if lin is None or any(v <= lin for k, v in run["medians_ns"].items() if k.startswith(case + "/") and not k.endswith("/lin")):
                return 3
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
