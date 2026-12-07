#!/usr/bin/env bash
# Run from the workspace root. A renamed or accidentally unignored test fails
# its own invocation, even when the other tests in the group still pass.
set -euo pipefail

run_ignored() {
    cargo nextest run -p "$1" --test "$2" --run-ignored only --no-tests=fail -- --exact "$3"
}

case "${1:-}" in
    slow)
        export TIDEPACK_SLOW_TESTS=1
        cargo nextest run --workspace
        run_ignored tidepack-scan scan rescan_100k_unchanged_files_fast
        run_ignored tidepack-e2e sync gc_push_snap_torture
        run_ignored tidepack-transport sync gc::cleanup_spans_wire_pages
        for backend in in_process over_wire over_s3; do
            run_ignored tidepack-transport sync "${backend}::ownership::two_pushers_never_lose_snapshots"
        done
        ;;
    docker)
        cargo build --locked -p tidepack-cli
        run_ignored tidepack-e2e real_ssh real_ssh_with_toxiproxy
        run_ignored tidepack-e2e s3_docker s3_push_pull_through_minio
        ;;
    *)
        echo 'usage: test-suite.sh slow|docker' >&2
        exit 2
        ;;
esac
