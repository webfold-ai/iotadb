#!/usr/bin/env python3
"""Publish local Parquet files as typed bounded Lorelake dataset shards."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import sys

spec = importlib.util.spec_from_file_location("dataset_export", Path(__file__).with_name("funes-export.py"))
export = importlib.util.module_from_spec(spec)
spec.loader.exec_module(export)


def parquet_shards(paths):
    import pyarrow as pa
    import pyarrow.parquet as pq

    schema = None
    index = 0
    for path in paths:
        if not path.is_file() or path.is_symlink():
            raise ValueError("not a regular Parquet file")
        parquet = pq.ParquetFile(path)
        if schema is None:
            schema = parquet.schema_arrow
        elif not schema.equals(parquet.schema_arrow, check_metadata=True):
            raise ValueError("inconsistent Parquet schemas")
        # Preserve physical bytes when possible, otherwise re-encode bounded
        # batches and recursively bisect oversized serialized batches.
        if path.stat().st_size <= export.LIMIT:
            data = path.read_bytes()
            yield f"data/train-{index:05d}.parquet", data
            index += 1
            continue
        def encode(table):
            output = pa.BufferOutputStream()
            pq.write_table(table, output, compression="zstd")
            data = output.getvalue().to_pybytes()
            if len(data) <= export.LIMIT:
                yield data
            elif table.num_rows <= 1:
                raise ValueError("one Parquet row exceeds object limit")
            else:
                mid = table.num_rows // 2
                yield from encode(table.slice(0, mid))
                yield from encode(table.slice(mid))
        for batch in parquet.iter_batches(batch_size=4096):
            for data in encode(pa.Table.from_batches([batch], schema=schema)):
                yield f"data/train-{index:05d}.parquet", data
                index += 1
    if index == 0:
        raise ValueError("no Parquet shards")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("paths", type=Path, nargs="+")
    parser.add_argument("--endpoint", required=True)
    parser.add_argument("--dataset", required=True)
    parser.add_argument("--approved-import", action="store_true", required=True)
    args = parser.parse_args()
    store = export.Store(args.endpoint, os.environ.get("IOTADB_TOKEN"), args.dataset)
    print(json.dumps(export.publish_files(store, parquet_shards(args.paths), True, incremental=True)))


if __name__ == "__main__":
    main()
