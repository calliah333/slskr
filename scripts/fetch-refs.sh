#!/usr/bin/env bash
# Clone the upstream reference checkouts into ref/ (git-ignored, never a build input) at
# the commits slskr's behaviour was compared against.
set -euo pipefail
cd "$(dirname "$0")/.."
fetch() { # name url commit
  [ -d "ref/$1/.git" ] || git clone --quiet "$2" "ref/$1"
  git -C "ref/$1" fetch --quiet origin "$3" 2>/dev/null || true
  git -C "ref/$1" checkout --quiet --detach "$3"
  echo "ref/$1 at $3"
}
fetch slskd https://github.com/slskd/slskd f4accbf9f6437e49374682eacaf520010de5c775
fetch Soulseek.NET https://github.com/jpdillingham/Soulseek.NET 10f2c464c610edd9a1d11cf52f5601c24d374dad
