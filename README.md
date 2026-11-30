<!--
Copyright © 2026 Michael Shields

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
-->

# freshl

A modern replacement for `ls`.

## Installation

With [Homebrew](https://brew.sh/), which builds from source:

```bash
brew install shields/tap/freshl
```

Or from [crates.io](https://crates.io/crates/freshl):

```bash
cargo install --locked freshl
```

## Releases

Every commit that passes CI and is still the tip of `main` gets a
`v0.YYYYMMDD.N` tag. The [Homebrew tap](https://msrl.dev/homebrew-tap) picks up
new tags and proposes the formula update; see its
[release documentation](https://msrl.dev/homebrew-tap/blob/main/docs/releases.md).
The formula template is `packaging/homebrew/formula.rb.in`.

`freshl --version` from a Homebrew build prints the release version and the
source commit, for example
`0.20261029.1 (0123456789abcdef0123456789abcdef01234567)`. Other builds print
only the crate version.

## Behavior

`freshl` supports the greatest hits of `ls` options: `-R`, `-S`, `-t`, `-r`, and
`-d`.

Unlike `ls`, `-S` and `-t` put the largest/newest files at the bottom of the
output. Also unlike `ls`, you can use `-r` again to double-reverse: `-rt` will
output the oldest files last. `-rr` or `-rrrr` will have no effect, but you can
`ls` like a pirate.

`-R` skips gitignored and dotfile dirs by default. Like `ripgrep`, `-u` lifts
that one level at a time: `-u` descends into gitignored dirs, and `-uu` also
descends into dotfile dirs. If the starting directory is itself gitignored, `-R`
automatically descends into gitignored dirs for that listing. This applies to
both the current directory and explicit path arguments.

Symlinks are always followed: a row reads `name → target` (or
`name → mid → target` for multi-hop), with the final target in its natural
per-kind color. A broken link still shows the full chain up to the break, with
the unresolved target in red; its mode and size columns are dimmed, since they
describe the link itself rather than a resolved file.

## Display

Color output is configured with `$LS_COLORS`, compatible with GNU `ls`. Apart
from that, there are _no display options_. You get it my way.

- Integrated Git status.
- File modes are in octal, e.g., `644` instead of `rw-r--r--`.
- Timestamps are always UTC.
- Directories sort first. Since symlinks-to-directories are followed, they sort
  with their targets.
- On case-insensitive filesystems, such as APFS, sorting is case-insensitive.

There is also context-sensitive dimming to deemphasize less-useful information:

- File modes are dimmed if they are the default for your current `umask`.
- Owners are dimmed if they match the owner of the containing directory.
- Groups are dimmed if they are the primary group for that user.
- If a file size is 1 MB or more, the low-order digits are dimmed in groups of
  six. For example, a file of size 14142135 would have only `14` undimmed.
- Timestamps are dimmed progressively with age, leaving undimmed the part that
  best distinguishes them from now: the day and `HH:MM:SS` at first, the day and
  `HH:MM` after an hour, the month and day after 24 hours, and the full date
  after six months. Future timestamps are fully undimmed.

## Recommended usage

```bash
if which freshl >/dev/null; then
    alias l='freshl'
else
    alias l='ls -lA'
fi
```

## Development

Install Rust, Bun, and GitHub CLI, then run `make actions-lock-install` once to
install the pinned workflow lockfile tool. `make lint` checks offline workflow
coverage as well as Rust and Markdown. `make actions-lock` regenerates workflow
locks; `make actions-lock-verify` verifies their online provenance.
