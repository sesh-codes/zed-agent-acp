#!/usr/bin/env bash
# Builds zed-agent-acp inside a copy of Zed's source, at the version in `zed-version`.
# Usage: ./build.sh [check|test|build]   (build puts the program in out/)
set -euo pipefail
cd "$(dirname "$0")"
read -r tag commit < zed-version

if [ ! -d zed ]; then
  git clone --quiet --depth 1 --branch "$tag" https://github.com/zed-industries/zed zed
fi
# A tag can be moved; the commit is what was read and tested.
if [ "$(git -C zed rev-parse HEAD)" != "$commit" ]; then
  echo "zed/ isn't at $commit ($tag). Delete it to fetch it again." >&2
  exit 1
fi

rm -rf zed/crates/zed_agent_acp
cp -R bridge zed/crates/zed_agent_acp
grep -q '"crates/zed_agent_acp"' zed/Cargo.toml ||
  perl -0pi -e 's|(    "crates/zed",\n)|$1    "crates/zed_agent_acp",\n|' zed/Cargo.toml
grep -q '"crates/zed_agent_acp"' zed/Cargo.toml

cd zed
case "${1:-build}" in
  check) cargo check -p zed_agent_acp ;;
  test) cargo test -p zed_agent_acp ;;
  build)
    # The debug info is most of the size, and nobody reads it here.
    CARGO_PROFILE_RELEASE_DEBUG=false CARGO_PROFILE_RELEASE_STRIP=symbols \
      cargo build --release -p zed_agent_acp ${TARGET:+--target "$TARGET"}
    mkdir -p ../out
    cp "target/${TARGET:+$TARGET/}release/zed-agent-acp" ../out/
    ;;
  *) echo "check, test or build" >&2; exit 2 ;;
esac
