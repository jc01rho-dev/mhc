#!/usr/bin/env python3
"""Print the `-p <crate>` arguments for one CI test shard.

Usage: scripts/ci-shard.py <shards> <index>   (index is 1-based)

Every workspace member lands in exactly one shard, so a crate added later is never skipped.
Members are weighted by estimated run seconds: their #[test] count at
AVG_TESTS_PER_SECOND plus, for the crates that carry a measured slow test
(SLOW_TEST_SECONDS), the max of that slow test and the count estimate - a
shard's wall time is its slowest test, not the sum, so the slow test is not
doubled. 2026-12-13 logs show one 173s property test dominating its shard
while the file-count weighting spread test counts 5,283-8,294 across shards.
Members are assigned greedily (heaviest first, to the lightest shard) so the
shards finish at similar times. The test count is a heuristic: the regex also
counts #[test] in comments/strings and misses rstest/proptest-generated tests.
"""
import json
import pathlib
import re
import subprocess
import sys

TEST_ATTR = re.compile(r"#\[(tokio::)?test\b")

# Slowest-single-test seconds measured from the 2026-12-13 CI logs (nextest SLOW
# lines), keyed by crate. Test-target names ("crate::target") collapse to the crate.
# Not in the workspace anymore? main() warns on stderr so the entry does not rot
# silently. Update when a slow test moves shards or a new one appears.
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


def estimated_seconds(name: str, manifest: pathlib.Path) -> float:
    by_count = weight(manifest) / AVG_TESTS_PER_SECOND
    slow = SLOW_TEST_SECONDS.get(name, 0.0)
    return max(by_count, slow)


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
            (estimated_seconds(p["name"], pathlib.Path(p["manifest_path"])), p["name"])
            for p in metadata["packages"]
            if p["id"] in members
        ),
        key=lambda item: (-item[0], item[1]),
    )
    member_names = {name for _, name in packages}
    for stale in sorted(set(SLOW_TEST_SECONDS) - member_names):
        print(f"ci-shard: SLOW_TEST_SECONDS key {stale!r} is not a workspace member", file=sys.stderr)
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
