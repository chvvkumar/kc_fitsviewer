#!/usr/bin/env bash
# Computes the version of the next release from the Cargo.toml version and the existing tags.
#
#   next-version.sh main|dev|snd   print the version to release from a push to that branch
#   next-version.sh check-main     print the stable version a pull request into main would release;
#                                  also fails unless it is above every existing stable tag
#   next-version.sh released B     print the tag of branch B's channel that sits on HEAD, if any
#   next-version.sh last B         print the nearest tag of branch B's channel reachable from HEAD, if any
#   next-version.sh --self-test    run the built-in table of cases
#
# Grammar: X.Y.Z (main), X.Y.Z-beta.N (dev), X.Y.Z-beta.N.alpha.M (snd). Tags are "v" + version.
# Needs bash and git only, so it runs the same on Windows (Git Bash) and Linux runners.
set -euo pipefail

NUM='(0|[1-9][0-9]*)'
CR=$'\r'

# compute MODE CARGO_VERSION, with the existing tags on stdin, one per line.
# Prints the version, or prints a reason on stderr and returns 1.
compute() {
  local mode=$1 ver=$2 line
  local -a tags=()
  while IFS= read -r line || [ -n "$line" ]; do
    tags+=("${line%"$CR"}")
  done

  if [[ ! $ver =~ ^$NUM\.$NUM\.$NUM$ ]]; then
    echo "Cargo.toml version '$ver' is not X.Y.Z" >&2
    return 1
  fi
  local X=${BASH_REMATCH[1]} Y=${BASH_REMATCH[2]} Z=${BASH_REMATCH[3]}

  # One pass: is this version already released, is any stable tag at or above it, highest beta.
  local t exists=0 blocked="" beta=0
  for t in ${tags[@]+"${tags[@]}"}; do
    if [[ $t =~ ^v$NUM\.$NUM\.$NUM$ ]]; then
      local a=${BASH_REMATCH[1]} b=${BASH_REMATCH[2]} c=${BASH_REMATCH[3]}
      if [ "$a" = "$X" ] && [ "$b" = "$Y" ] && [ "$c" = "$Z" ]; then exists=1; fi
      if ((a > X || (a == X && (b > Y || (b == Y && c >= Z))))); then blocked=$t; fi
    elif [[ $t =~ ^v$X\.$Y\.$Z-beta\.$NUM$ ]]; then
      if ((BASH_REMATCH[1] > beta)); then beta=${BASH_REMATCH[1]}; fi
    fi
  done

  case $mode in
    main | check-main)
      if ((exists)); then
        echo "tag v$ver already exists: raise the version in Cargo.toml" >&2
        return 1
      fi
      if [ "$mode" = check-main ] && [ -n "$blocked" ]; then
        echo "version $ver is not above the stable release $blocked" >&2
        return 1
      fi
      echo "$ver"
      ;;
    dev | snd)
      if [ -n "$blocked" ]; then
        echo "version $ver is not above the stable release $blocked: raise the version in Cargo.toml" >&2
        return 1
      fi
      if [ "$mode" = dev ]; then
        echo "$ver-beta.$((beta + 1))"
        return 0
      fi
      local alpha=0
      for t in ${tags[@]+"${tags[@]}"}; do
        if [[ $t =~ ^v$X\.$Y\.$Z-beta\.$beta\.alpha\.$NUM$ ]] && ((BASH_REMATCH[1] > alpha)); then
          alpha=${BASH_REMATCH[1]}
        fi
      done
      echo "$ver-beta.$beta.alpha.$((alpha + 1))"
      ;;
    *)
      echo "unknown branch '$mode' (expected main, dev or snd)" >&2
      return 1
      ;;
  esac
}

# channel_tag BRANCH, with tags on stdin: prints the first tag that is a release of that branch's
# channel (main: stable, dev: beta, snd: alpha), or nothing.
channel_tag() {
  local re line
  case $1 in
    main) re="^v$NUM\\.$NUM\\.$NUM$" ;;
    dev) re="^v$NUM\\.$NUM\\.$NUM-beta\\.$NUM$" ;;
    snd) re="^v$NUM\\.$NUM\\.$NUM-beta\\.$NUM\\.alpha\\.$NUM$" ;;
    *)
      echo "unknown branch '$1' (expected main, dev or snd)" >&2
      return 1
      ;;
  esac
  while IFS= read -r line || [ -n "$line" ]; do
    line=${line%"$CR"}
    if [[ $line =~ $re ]]; then
      echo "$line"
      return 0
    fi
  done
}

# last_channel_tag BRANCH: nearest tag of that channel reachable from HEAD, or nothing.
# The globs are looser than the grammar; the result is only used as a diff base.
last_channel_tag() {
  local -a pick
  case $1 in
    main) pick=(--match 'v[0-9]*' --exclude '*-*') ;;
    dev) pick=(--match 'v[0-9]*-beta.[0-9]*' --exclude '*alpha*') ;;
    snd) pick=(--match 'v[0-9]*-beta.[0-9]*.alpha.[0-9]*') ;;
    *)
      echo "unknown branch '$1' (expected main, dev or snd)" >&2
      return 1
      ;;
  esac
  git describe --tags --abbrev=0 "${pick[@]}" HEAD 2>/dev/null || true
}

cargo_version() {
  # First version key of the [package] table.
  sed -n '/^\[package\]/,/^\[/{s/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p;}' "$1" | head -n 1
}

self_test() {
  local fails=0 count=0
  # check MODE CARGO_VERSION EXPECTED TAG...   (EXPECTED is FAIL when the call must be refused)
  check() {
    local mode=$1 ver=$2 want=$3 got
    shift 3
    got=$(printf '%s\n' "$@" | compute "$mode" "$ver" 2>/dev/null) || got=FAIL
    count=$((count + 1))
    if [ "$got" != "$want" ]; then
      fails=$((fails + 1))
      echo "FAIL: $mode $ver [$*]: expected $want, got $got" >&2
    fi
  }

  # First release ever: no tags at all.
  check snd 0.1.0 0.1.0-beta.0.alpha.1
  check dev 0.1.0 0.1.0-beta.1
  check main 0.1.0 0.1.0
  check check-main 0.1.0 0.1.0

  # Alphas count up under beta 0 until the first promotion.
  check snd 0.2.0 0.2.0-beta.0.alpha.3 v0.2.0-beta.0.alpha.1 v0.2.0-beta.0.alpha.2
  check dev 0.2.0 0.2.0-beta.1 v0.2.0-beta.0.alpha.1 v0.2.0-beta.0.alpha.2

  # After a promotion to dev the alpha counter restarts under the new beta.
  check snd 0.2.0 0.2.0-beta.1.alpha.1 v0.2.0-beta.0.alpha.1 v0.2.0-beta.0.alpha.2 v0.2.0-beta.1
  check snd 0.2.0 0.2.0-beta.1.alpha.2 v0.2.0-beta.0.alpha.5 v0.2.0-beta.1 v0.2.0-beta.1.alpha.1
  check dev 0.2.0 0.2.0-beta.2 v0.2.0-beta.0.alpha.1 v0.2.0-beta.1 v0.2.0-beta.1.alpha.4
  check main 0.2.0 0.2.0 v0.1.0 v0.2.0-beta.1 v0.2.0-beta.1.alpha.1

  # Numbers compare as numbers, not as text.
  check dev 0.2.0 0.2.0-beta.11 v0.2.0-beta.9 v0.2.0-beta.10 v0.2.0-beta.2
  check snd 0.2.0 0.2.0-beta.10.alpha.11 v0.2.0-beta.9 v0.2.0-beta.10 v0.2.0-beta.10.alpha.9 v0.2.0-beta.10.alpha.10 v0.2.0-beta.9.alpha.50
  check dev 0.10.0 0.10.0-beta.1 v0.9.0
  check dev 1.0.0 1.0.0-beta.1 v0.99.99

  # After a stable release without a version bump every branch refuses.
  check snd 0.1.0 FAIL v0.1.0
  check dev 0.1.0 FAIL v0.1.0 v0.1.0-beta.1
  check main 0.1.0 FAIL v0.1.0
  check check-main 0.1.0 FAIL v0.1.0

  # After the bump the counters start again for the new version.
  check snd 0.1.1 0.1.1-beta.0.alpha.1 v0.1.0 v0.1.0-beta.3 v0.1.0-beta.3.alpha.7
  check dev 0.1.1 0.1.1-beta.1 v0.1.0 v0.1.0-beta.3

  # A version below an existing stable release.
  check snd 0.9.0 FAIL v1.0.0
  check dev 0.9.0 FAIL v1.0.0
  check check-main 0.9.0 FAIL v1.0.0
  check main 0.9.0 0.9.0 v1.0.0

  # Junk tags and tags of other versions are ignored.
  check dev 0.2.0 0.2.0-beta.2 foo v0.2.0-beta.x v0.2.0-rc.5 0.2.0-beta.9 v0.2.0-beta.09 v0.2.0-beta.7extra \
    v0.2.0-beta. v0.2.0-beta.8.alpha v0.2.0-beta.1 v0.3.0-beta.6 V0.2.0-beta.5 v0.2.0-beta.4-x v00.2.0-beta.9 ""
  check snd 0.2.0 0.2.0-beta.1.alpha.2 v0.2.0-beta.1 v0.2.0-beta.1.alpha.1 v0.2.0-beta.1.alpha.x v0.2.0-beta.1.alpha.07 \
    v0.2.0-beta.1.alpha.9.1 v0.2.0-beta.01.alpha.9 v0.3.0-beta.1.alpha.9 xv0.2.0-beta.1.alpha.9
  check snd 0.2.0 0.2.0-beta.0.alpha.1 v9.9.9-beta.1 v9.9.9-beta.1.alpha.1 v1.2 v1.2.3.4 latest
  check main 0.2.0 0.2.0 v0.2.0-beta.1 v0.2.00 v0.2.0.0 0.2.0

  # Line endings from Windows tools.
  check dev 0.2.0 0.2.0-beta.4 $'v0.2.0-beta.3\r' $'v0.1.0\r'

  # Malformed Cargo versions and unknown branches.
  check dev 0.1 FAIL
  check dev 0.1.0-beta.1 FAIL
  check dev 01.2.3 FAIL
  check dev "" FAIL
  check feature 0.1.0 FAIL

  # A commit that already carries a tag of the branch's channel is not released again.
  check_tag() {
    local branch=$1 want=$2 got
    shift 2
    got=$(printf '%s\n' "$@" | channel_tag "$branch" 2>/dev/null) || got=FAIL
    count=$((count + 1))
    if [ "$got" != "$want" ]; then
      fails=$((fails + 1))
      echo "FAIL: released $branch [$*]: expected '$want', got '$got'" >&2
    fi
  }
  check_tag snd ""
  check_tag snd v0.2.0-beta.1.alpha.2 v0.2.0-beta.1.alpha.2
  check_tag snd "" v0.2.0-beta.1 v0.2.0 junk v0.2.0-beta.1.alpha.x v0.2.0-beta.1.alpha.02
  check_tag dev v0.2.0-beta.3 v0.2.0-beta.2.alpha.9 $'v0.2.0-beta.3\r' v0.2.0
  check_tag dev "" v0.2.0-beta.2.alpha.9 v0.2.0 v0.2.0-beta.x
  check_tag main v0.2.0 v0.2.0-beta.3 v0.2.0-beta.3.alpha.1 v0.2.0
  check_tag main "" v0.2.0-beta.3 v0.2 v0.2.0.1 0.2.0
  check_tag feature FAIL v0.2.0

  # The Cargo.toml reader takes the [package] version only.
  local tmp
  tmp=$(mktemp)
  printf '[package]\nname = "x"\nversion = "1.2.3"\r\n\n[dependencies]\nversion = "9.9.9"\n' >"$tmp"
  count=$((count + 1))
  if [ "$(cargo_version "$tmp" | tr -d '\r')" != 1.2.3 ]; then
    fails=$((fails + 1))
    echo "FAIL: cargo_version read '$(cargo_version "$tmp")'" >&2
  fi
  rm -f "$tmp"

  if ((fails)); then
    echo "self-test: $fails of $count cases failed" >&2
    return 1
  fi
  echo "self-test: $count cases passed"
}

case ${1:-} in
  --self-test)
    self_test
    ;;
  released)
    git tag --points-at HEAD | channel_tag "${2:-}"
    ;;
  last)
    last_channel_tag "${2:-}"
    ;;
  main | dev | snd | check-main)
    root=$(git rev-parse --show-toplevel)
    ver=$(cargo_version "$root/Cargo.toml" | tr -d '\r')
    git -C "$root" tag --list | compute "$1" "$ver"
    ;;
  *)
    echo "usage: next-version.sh main|dev|snd|check-main|released BRANCH|last BRANCH|--self-test" >&2
    exit 2
    ;;
esac
