#!/usr/bin/env bash
# Builds Dirigent for Linux inside Docker: nothing but Docker is needed on this machine.
#
#   compiler/compile.sh            build the image (cached after the first run), then the app (release)
#   compiler/compile.sh --clean    the same from scratch: drops the build output and the crate caches first
#
# The binaries land in target/compiler/release/ (dirigent, dirigent-hook), owned by you. Downloaded crates are kept
# in Docker volumes between runs, so later builds only compile what changed.
set -euo pipefail

IMAGE="dirigent-compiler"
VOLUMES=(dirigent-compiler-registry dirigent-compiler-git)

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
out="$repo/target/compiler"

# ---- output -----------------------------------------------------------------------------------------------------

if [[ -t 1 ]]; then
    B=$'\e[1m' D=$'\e[2m' R=$'\e[0m' RED=$'\e[31m' GRN=$'\e[32m' YEL=$'\e[33m' BLU=$'\e[34m' CYN=$'\e[36m'
else
    B="" D="" R="" RED="" GRN="" YEL="" BLU="" CYN=""
fi
step_no=0
steps=3

banner() {
    echo
    echo "${CYN}${B}  ╭──────────────────────────────────────╮${R}"
    echo "${CYN}${B}  │   Dirigent · Linux build in Docker   │${R}"
    echo "${CYN}${B}  ╰──────────────────────────────────────╯${R}"
    echo
}
step() {
    step_no=$((step_no + 1))
    echo "${BLU}${B}[$step_no/$steps]${R} ${B}$*${R}"
}
info() { echo "      ${D}$*${R}"; }
ok() { echo "      ${GRN}✔${R} $*"; }
warn() { echo "      ${YEL}!${R} $*"; }
fail() {
    echo "${RED}${B}  ✘ $*${R}" >&2
    exit 1
}
elapsed() {
    local s=$((SECONDS - $1))
    if ((s >= 60)); then echo "$((s / 60)) min $((s % 60)) s"; else echo "$s s"; fi
}

usage() {
    sed -n '2,8p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

# ---- arguments ----------------------------------------------------------------------------------------------------

clean=false
for arg in "$@"; do
    case "$arg" in
        --clean) clean=true ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            usage >&2
            fail "unknown option: $arg"
            ;;
    esac
done
$clean && steps=4

# ---- checks -------------------------------------------------------------------------------------------------------

banner
command -v docker >/dev/null || fail "docker is not installed"
docker info >/dev/null 2>&1 || fail "can't reach the Docker daemon (is it running, and may you use it?)"
rust="$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$repo/rust-toolchain.toml")"
[[ -n "$rust" ]] || fail "no channel in rust-toolchain.toml"
version="$(sed -n 's/^version *= *"\(.*\)"/\1/p' "$repo/Cargo.toml" | head -1)"
info "version  ${B}${version:-?}${R}${D}   rust ${rust}   commit $(git -C "$repo" rev-parse --short HEAD 2>/dev/null || echo '-')${R}"
echo

total=$SECONDS

# ---- clean --------------------------------------------------------------------------------------------------------

if $clean; then
    step "Cleaning"
    if [[ -d "$out" ]]; then
        rm -rf "$out"
        ok "removed ${out#"$repo"/}"
    else
        info "no build output yet"
    fi
    for v in "${VOLUMES[@]}"; do
        if docker volume inspect "$v" >/dev/null 2>&1; then
            docker volume rm "$v" >/dev/null
            ok "removed the crate cache $v"
        fi
    done
    echo
fi

# ---- image --------------------------------------------------------------------------------------------------------

step "Building the image ${CYN}$IMAGE${R}${B} (Ubuntu 24.04, Rust $rust)"
t=$SECONDS
build_args=(--build-arg "RUST_VERSION=$rust" -t "$IMAGE" -f "$repo/compiler/Dockerfile")
$clean && build_args+=(--pull --no-cache)
log="$(mktemp)"
trap 'rm -f "$log"' EXIT
# The context is the compiler folder alone: nothing of the repo has to be sent to the daemon.
if ! docker build "${build_args[@]}" "$repo/compiler" >"$log" 2>&1; then
    tail -n 30 "$log" >&2
    fail "the image didn't build (its last lines are above)"
fi
ok "image ready ${D}($(elapsed $t))${R}"
echo

# ---- compile ------------------------------------------------------------------------------------------------------

step "Compiling ${CYN}cargo build --release --locked${R}"
info "output   ${out#"$repo"/}/release"
echo
t=$SECONDS
tty=()
[[ -t 1 ]] && tty=(-t)
if ! docker run --rm "${tty[@]}" \
    --user "$(id -u):$(id -g)" \
    -e HOME=/tmp \
    -e CARGO_TARGET_DIR=/src/target/compiler \
    -e CARGO_TERM_COLOR="$([[ -t 1 ]] && echo always || echo never)" \
    -v "$repo":/src \
    -v "${VOLUMES[0]}":/opt/cargo/registry \
    -v "${VOLUMES[1]}":/opt/cargo/git \
    "$IMAGE" cargo build --release --locked; then
    echo
    fail "compiling failed ($(elapsed $t))"
fi
echo
ok "compiled ${D}($(elapsed $t))${R}"
echo

# ---- result -------------------------------------------------------------------------------------------------------

step "Done"
for b in dirigent dirigent-hook; do
    f="$out/release/$b"
    [[ -x "$f" ]] || fail "$b is missing from ${out#"$repo"/}/release"
    ok "$(printf '%-14s' "$b") ${D}$(du -h "$f" | cut -f1)${R}   ${f#"$repo"/}"
done
echo
echo "  ${GRN}${B}Build finished in $(elapsed $total).${R} Run it: ${B}target/compiler/release/dirigent${R}"
echo
