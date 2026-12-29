#!/bin/sh
# Runs the commands that ci.yml's job plan wrote for a job, one on each line of STEPS: name, project, folder and words, with a tab between them.
# Managed by the kit: never edit it here. PROJECT: only its lines. Exit 0: all passed. 1: one failed. 2: there was none, or one could not run.
set -u
tab=$(printf '\t')
code=0 ran=0 failed=
keep='PATH HOME USER LOGNAME SHELL TERM LANG TMPDIR CARGO_HOME RUSTUP_HOME JAVA_HOME DEVELOPER_DIR SDKROOT SSL_CERT_FILE SSL_CERT_DIR
RUNNER_OS RUNNER_ARCH RUNNER_TEMP RUNNER_TOOL_CACHE GITHUB_ACTIONS GITHUB_WORKSPACE GITHUB_REPOSITORY GITHUB_REF GITHUB_REF_NAME GITHUB_SHA
GITHUB_BASE_REF GITHUB_HEAD_REF GITHUB_EVENT_NAME GITHUB_RUN_ID CARGO_PROFILE_DEV_DEBUG'
while IFS= read -r line; do
    [ -n "$line" ] || continue
    IFS=$tab
    set -f
    # shellcheck disable=SC2086  # the tabs split it, and nothing else does
    set -- $line
    unset IFS
    name=$1 project=$2 folder=$3
    shift 3
    [ -z "${PROJECT:-}" ] || [ "$PROJECT" = "$project" ] || continue
    echo "== $name [$project]: $*"
    # Only these variables reach the code of a package.
    for v in CI=true LC_ALL=C.UTF-8 CARGO_INCREMENTAL=0 AWS_LC_SYS_USE_SYSTEM=0 CARGO_ENCODED_RUSTFLAGS= CARGO_ENCODED_RUSTDOCFLAGS= GIT_OPTIONAL_LOCKS=0; do
        set -- "$v" "$@"
    done
    for v in $keep; do
        eval "value=\${$v-}"
        [ -z "$value" ] || set -- "$v=$value" "$@"
    done
    ran=$((ran + 1)) now=0
    (cd "$folder" && exec env -i "$@") < /dev/null || now=$?
    [ "$now" = 0 ] && continue
    failed="$failed
FAILED $name [$project]: exit $now"
    # 126 and 127: the program is missing; more: a signal ended it.
    if [ "$now" -ge 126 ]; then code=2; elif [ "$code" = 0 ]; then code=1; fi
    [ "$name" != rust.toolchain ] || break
done << LIST
${STEPS:-}
LIST
if [ "$ran" = 0 ]; then
    echo "steps: the job plan gave this job nothing to run"
    exit 2
fi
[ -z "$failed" ] && echo "steps: $ran ok" || echo "$failed"
exit "$code"
