#!/usr/bin/env python3
"""Print the `-p <crate>` arguments for one CI test shard.

Usage: scripts/ci-shard.py <shards> <index>   (index is 1-based)

Every workspace member lands in exactly one shard, so a crate added later is never skipped.
Members are weighted by their #[test] count plus the measured duration of their slowest
test (see SLOW_TEST_SECONDS), which decides shard wall time more than the file count does:
2026-12-13 logs show one 173s property test dominating its shard while the file-count
weighting spread test counts 5,283-8,294 across shards. Members are assigned greedily
(heaviest first, to the lightest shard) so the shards finish at similar times.
"""
import json
import pathlib
import re
import subprocess
import sys

TEST_ATTR = re.compile(r"#\[(tokio::)?test\b")

# Slowest-single-test seconds measured from the 2026-12-13 CI logs (nextest SLOW lines),
# keyed by crate. Converted to test-count units at AVG_TESTS_PER_SECOND below, since a
# shard's wall time is one slow test, not the sum of its test counts. Update when a slow
# test moves shards or a new one appears. Test targets of a crate ("crate::target")
# collapse to the crate name.
SLOW_TEST_SECONDS = {
    "maho-memory-core": 173.174,
    "maho-senpi-task": 108.949,
    "maho-omo-skill-pointers": 67.61,
}
AVG_TESTS_PER_SECOND = 55  # mean test throughput across the 2026-12-13 shards


def weight(manifest: pathlib.Path) -> int:
    count = 0
    for path in manifest.parent.rglob("*.rs"):
        if "target" in path.parts:
            continue
        try:
            count += len(TEST_ATTR.findall(path.read_text(errors="ignore")))
        except OSError:
            pass
    return count


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    shards, index = int(sys.argv[1]), int(sys.argv[2])
    if not 1 <= index <= shards:
        print(f"index {index} is outside 1..{shards}", file=sys.stderr)
        return 2
    metadata = json.loads(
        subprocess.run(
            ["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
    )
    members = set(metadata["workspace_members"])
    packages = sorted(
        (
            (
                weight(pathlib.Path(p["manifest_path"]))
                + round(SLOW_TEST_SECONDS.get(p["name"], 0) * AVG_TESTS_PER_SECOND),
                p["name"],
            )
            for p in metadata["packages"]
            if p["id"] in members
        ),
        key=lambda item: (-item[0], item[1]),
    )
    loads = [0] * shards
    assigned: list[list[str]] = [[] for _ in range(shards)]
    for cost, name in packages:
        target = min(range(shards), key=lambda i: (loads[i], i))
        loads[target] += max(cost, 1)
        assigned[target].append(name)
    print(" ".join(f"-p {name}" for name in sorted(assigned[index - 1])))
    return 0


if __name__ == "__main__":
    sys.exit(main())
