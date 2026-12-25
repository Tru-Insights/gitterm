#!/bin/sh
# Stage 6 polling fixture. Accept only the release test's read endpoints.
set -eu
printf '%s\n' "$*" >> "$GITTERM_STAGE6_GH_LOG"
case "$*" in
    --version) exit 0 ;;
    "auth token --user fixture-"[123]) printf '%s\n' "fixture-token"; exit 0 ;;
esac
test "$1" = api
conditional=false
for arg do
    case "$arg" in
        "If-None-Match: fixture") conditional=true ;;
    esac
    endpoint=$arg
done
case "$endpoint" in
    repos/example-[123]/repo/commits/head/check-runs\?per_page=100) body='{"check_runs":[]}' ;;
    repos/example-[123]/repo/commits/head/status\?per_page=100) body='{"statuses":[]}' ;;
    repos/example-[123]/repo/branches/main) body='{}' ;;
    repos/example-[123]/repo/rules/branches/main) body='[]' ;;
    repos/example-[123]/repo/pulls/*/reviews\?per_page=100|repos/example-[123]/repo/*/*/comments\?per_page=100) body='[]' ;;
    repos/example-[123]/repo/pulls/[0-9]*) body='{"state":"open","head":{"sha":"head","ref":"topic","repo":{"full_name":"example-1/repo"}},"base":{"ref":"main"}}' ;;
    *) exit 2 ;;
esac
if "$conditional"; then
    printf 'HTTP/2 304 Not Modified\nETag: fixture\n\n'
else
    printf 'HTTP/2 200 OK\nETag: fixture\n\n%s\n' "$body"
fi
