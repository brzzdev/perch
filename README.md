# perch

A fast, interactive Git branch and worktree switcher. Pick a branch, fetch & fast-forward it, and clean up merged branches — all in one step.

## Features

- **Interactive branch picker** — fuzzy-select from every branch, with the worktree-backed ones showing their path (or pass a name directly)
- **Auto-stash** — dirty working tree? Changes are stashed before switching and restored after
- **Fast-forward pull** — fetches from origin and fast-forward merges, warns if the branch has diverged
- **Merged branch cleanup** — prompts to delete local branches that have been merged into the current branch, including ones held by a worktree (the worktree goes too)
- **Worktree support** — create, switch into, list, and remove worktrees with `perch wt`; `perch br` is the in-place counterpart

## Install

### Homebrew

On macOS or Linux:

```sh
brew install brzzdev/tap/perch
perch shell install
```

This installs the binary and its completions for zsh, bash and fish. `perch shell install` loads the shell integration, which the worktree `cd` hand-off needs — see [Shell integration](#shell-integration-required-for-cd). For completions, Homebrew's own directories have to be on your shell's completion path; see [Homebrew's shell completion guide](https://docs.brew.sh/Shell-Completion).

### Download a binary

Pick your platform and run:

```sh
# macOS (Apple silicon)
TARGET=aarch64-apple-darwin
# macOS (Intel)
TARGET=x86_64-apple-darwin
# Linux (arm64)
TARGET=aarch64-unknown-linux-musl
# Linux (x86_64)
TARGET=x86_64-unknown-linux-musl

curl -fsSL "https://github.com/brzzdev/perch/releases/latest/download/perch-$TARGET.tar.gz" | tar -xz
cd "perch-$TARGET"

# The binary
mkdir -p ~/.local/bin && mv perch ~/.local/bin/

# Completions, for zsh
mkdir -p ~/.zsh/completions && cp completions/_perch ~/.zsh/completions/
```

Make sure `~/.local/bin` is on your `PATH`, then load the shell integration — it's required for the worktree `cd` hand-off:

```sh
perch shell install
```

See [Shell integration](#shell-integration-required-for-cd) for what that does, and [Shell Completions](#shell-completions) for bash and fish.

The Linux builds are statically linked against musl, so they run on any distribution regardless of its glibc version.

The macOS binaries aren't signed or notarized. Downloading with `curl` as above is fine — quarantine is applied by the downloader, and `curl` doesn't set it. If you download through a browser instead, macOS will refuse to run the binary until you clear the flag:

```sh
xattr -d com.apple.quarantine ~/.local/bin/perch
```

### Build from source

Requires [Rust](https://rustup.rs) and [just](https://github.com/casey/just).

```sh
git clone https://github.com/brzzdev/perch.git
cd perch
just install
```

This builds a release binary and copies it to `~/.local/bin/perch`. Make sure `~/.local/bin` is on your `PATH`, then run `perch shell install`.

## Usage

Three verbs, one per intent:

| Command | Meaning |
| --- | --- |
| `perch <branch>` | Take me to it, wherever it lives. Creates nothing. |
| `perch br <branch>` | Check it out **in place**, in this worktree. |
| `perch wt <branch>` | Ensure it has its **own** worktree. |
| `perch wt <name> <branch>` | Give the branch a worktree with a shorter directory name. |

```sh
# Interactive — pick a branch from a list
perch

# Direct — go to a specific branch
perch main

# Refresh the current branch from its remote
perch .
```

Bare `perch <branch>` never has to ask which you meant, because git will not let the same branch be checked out twice: if a worktree already holds it, going there is the only legal move; if none does, checking it out here is.

With no branch named, all three verbs open the **same list** — every branch, with the worktree-backed ones showing their path, so "which of my branches has a worktree?" is answered by looking. The verb changes what Enter does, not what's on offer, and the prompt says which you're in:

```
? Switch to (type to filter):
Local
  > * main
      feature  ~/dev/worktrees/repo/feature
      spike
```

`perch br` draws the same rows, but greys out any branch another worktree holds — it promises a checkout *here*, and git won't allow one — saying inline where the branch went and what reaches it:

```
      feature  in ~/dev/worktrees/repo/feature — use `perch`
```

`perch .` fetches and brings the branch you're on up to date with its remote. A clean branch integrates with no prompt — fast-forwarding, or (when it has diverged, e.g. after rebasing through a web UI) rebasing your local commits onto the remote, which drops any already upstream and replays genuine new work. Only when the working tree is dirty does it stop to ask: **keep** the uncommitted work (stash, rebase, restore) or **discard** it (hard reset to the remote).

### Pull requests

Wherever you name a branch to go to, `pr:<n>` names a GitHub pull request's head branch, and `mr:<n>` a GitLab merge request's:

```sh
perch wt pr:123      # review it in its own worktree, tracking origin/<branch>
perch wt 123 pr:123  # …in a worktree directory named 123
perch br mr:45       # check it out in place
perch pr:123         # go to its worktree, or check it out here
```

Perch asks `gh` (for `pr:`) or `glab` (for `mr:`) about the request on `origin`, so that CLI must be installed and signed in (`glab` 1.100 or newer). From there it behaves exactly as if you had typed the branch name. A request from a fork is refused, as is one whose branch is neither on `origin` nor local, typically deleted on merge.

### From a script

`-C <path>` runs perch as if it had been started in `<path>`, as `git -C` does, so a script needs no `cd` first. It goes before the command word, as does `--hook-env`, in either order, or after `wt new`; a relative path resolves against the current directory, and each further `-C` against the one before it, with an empty one changing nothing. A path that isn't a directory fails before anything runs. `-C` sets where perch runs; the shell wrapper still follows any path perch prints, so `perch -C ~/src/repo feature` and `wt` without `--no-switch` move the shell as usual. `wt rm` judges its handoff from the shell's own directory, so it moves the shell to the main checkout only when the shell stood in a worktree it removed. The stale-branch cleanup never hands off.

```sh
perch -C ~/src/repo --hook-env PERCH_SESSION=review wt 77 pr:77 --no-switch
perch -C ~/src/repo --hook-env PERCH_SESSION=review wt rm 77
```

`--hook-env` hands the run's [hooks](#worktree-hooks) a variable of the caller's own.

`wt new` creates or finds a worktree exactly as `wt --no-switch` does, and does nothing else. It takes the repo and the hook variables after the subverb, so an agent harness can pre-approve creation with one prefix rule without also approving `wt rm`:

```sh
perch wt new -C ~/src/repo --hook-env PERCH_SESSION=review 77 pr:77
```

In a harness whose allow rules match a command prefix, the rule is `Bash(perch wt new *)`. `wt new` reads `-C` and `--hook-env` until `--` or its first other word, then a target, optionally after a worktree directory name. Any other option, a missing target, or an extra word is a usage error, and no word after `new` is a subverb, so `perch wt new rm feature` makes a directory named `rm`. See [ADR 0015](docs/adr/0015-creation-earns-a-subverb.md).

## Removing branches

```sh
perch br rm                    # multi-select local branches
perch br rm feature            # remove one local branch
perch br rm feature --upstream # offer origin/feature too, when it is the configured upstream
perch br rm feature --upstream --force
```

The picker lists every local branch. The branch you're on and branches held by another worktree stay visible but cannot be selected. A branch held by a linked worktree points to `wt rm`, which owns removing the worktree along with its branch; the main worktree instead asks you to check out another branch first.

Local rows use the same `↑N` marker and main-worktree merge judgement as `wt rm`. A named unmerged branch asks before using `git branch -D`; a non-interactive run needs `--force`. A branch that already landed by squash, rebase, or merge commit is proven equivalent, as in [stale cleanup](#cleaning-up-stale-branches), and goes without being asked about.

An upstream is offered only when the local branch explicitly tracks a same-named branch, such as `feature` tracking `origin/feature`. Perch never guesses from `origin`, never follows `feature` to a differently named upstream such as `origin/main`, and never offers a remote's default branch. Upstream deletion has its own default-off choice because removing both refs may discard the last names for commits that local deletion alone would preserve. Perch deletes the local branch first, then deletes the upstream only if its server tip has not changed since the choice was shown.

`--upstream` preselects eligible upstreams but keeps the confirmation. `--upstream --force` skips it; both are required outside a terminal. If you really have a branch named `rm`, `perch br -- rm` checks it out and `perch br rm rm` deletes it.

## Worktrees

```sh
# Interactive picker: every branch, worktree-backed ones showing their path.
# Selecting one without a worktree creates it; "Create new: <typed>" when the filter matches nothing.
perch wt

# DWIM — switch into the worktree for `feature`, or create one if it doesn't exist.
# If `feature` doesn't exist as a branch, a new one is created from the remote's default branch.
perch wt feature

# Use a directory name that differs from the branch
perch wt 545 renovate/realm-swiftlint-0.x

# Create or find the worktree, but leave this shell where it is
perch wt feature --no-switch
perch wt 545 renovate/realm-swiftlint-0.x --no-switch

# Create or find the worktree, and nothing else: no handoff, no subverbs
perch wt new 545 renovate/realm-swiftlint-0.x

# List all worktrees
perch wt ls

# Sweep stale worktrees without switching
perch wt prune --dry-run
perch wt prune

# Remove one or more worktrees, deleting the branch along with them
perch wt rm           # multi-select picker
perch wt rm feature   # specific
perch wt rm .         # the worktree you're standing in
perch wt rm . --force # …without being asked about uncommitted work
```

Worktrees land at `../worktrees/<repo>/<branch>` relative to the main checkout. Branch names with slashes (`feature/foo`) preserve their structure as subdirectories. Pass a separate worktree directory name to use one directory below the repository's worktree root instead, such as `../worktrees/<repo>/545`. The name cannot be `.`, `..`, or contain a path separator. A branch whose path would leave the worktree root, through an absolute path, an empty, `.`, or `..` component, or a symlink inside the root, is refused before perch touches the filesystem. If the branch already has a registered worktree, Perch uses its actual path and ignores the requested name.

If the worktree directory name collides with `list`, `ls`, `new`, `prune`, `remove`, or `rm`, put `--` before it: `perch wt -- rm feature`.

`--no-switch` suppresses the directory handoff to the shell wrapper. Creation, fetching, hooks, and stale-branch cleanup still run as usual.

Run `perch wt prune --dry-run` to see which worktrees would go and which need a decision. The preview fetches like a real run, then stops before removing anything. Both modes fetch only the refspecs that write under `refs/remotes/`, without tags, and skip the fetch with a warning when the remote is a group, has no such refspec, has a refspec that isn't valid UTF-8, or has a refspec whose exact destination may be a symbolic ref.

`perch wt prune` fetches and applies the [stale branch rules](#cleaning-up-stale-branches) to linked worktrees. It treats an upstream as gone only after fetching its remote successfully, and only when a plain ref under `refs/remotes/` tracks it, never a symbolic one. It clears missing registrations unless the branch is kept or still published. It skips in-progress Git operations and removes detached worktrees whose commits the default branch already reaches. A detached worktree with commits outside that history is listed with `↑` and stays. The main checkout, the shell's worktree, the worktree selected by `-C`, and branches in `perch.keep` always stay. So does a worktree whose own config, or the main checkout's, keeps its branch or tracks it from another server, and any worktree with a branch when the remote's URL goes through a helper, which can resolve it differently from each directory.

Safe worktrees go with their branches automatically. Tick any risky rows you also want removed. Outside a terminal, Perch lists those rows with their markers and leaves them alone. `--force` includes them without asking. Pruning never switches directories.

`wt rm .` removes the worktree you're in and `cd`s you back to the main checkout. If your cwd is the main checkout there's nothing for `.` to name, and it says so.

Removing a worktree destroys two things — a directory and a branch — so anything irreversible is shown before it happens. In the picker, rows carry markers: `●` for uncommitted changes, `◆` for initialized submodules (their repositories go with the worktree, along with any unpushed work inside them that perch can't check), `↑3` for commits that aren't merged anywhere (a bare `↑` when the branch has no upstream to count against). A branch that already landed draws no `↑`, as in [stale cleanup](#cleaning-up-stale-branches). A marked row is fair warning, so ticking it removes the worktree and deletes the branch outright. An unmarked row has nothing to lose, so it keeps git's own guards — no `--force` on the worktree, a plain `git branch -d` on the branch. If such a worktree turns out to be dirty after all (you changed it while the picker was open), git refuses and says so rather than discarding the work.

A named target like `wt rm .` has no row to carry a marker, so the same information arrives as a confirmation instead:

```
! ~/dev/worktrees/repo/spike has uncommitted changes
! spike has unmerged commits and no upstream
? Remove the worktree and delete spike anyway? [y/N] / esc
```

Nothing at risk means no prompt at all. `--force` (`-f`) skips it. In a pipe or CI run there's no way to show the warning or ask, so a risky removal refuses and exits non-zero unless you pass `--force`.

After a removable worktree passes those guards, `wt rm` moves its directory to a hidden sibling, removes the Git registration, and starts reclaiming the files in the background. The command returns once the original path and registration are gone, so disk space may come back shortly after `wt rm` exits. If background reclamation is interrupted, the next `wt` command retries the exact recorded trash path silently, except `wt prune --dry-run`. `wt prune` waits for Git to remove each selected checkout and leaves its parent directories alone. Before each removal it checks the worktree again and keeps any that changed while you were choosing.

Plain `perch <branch>` also knows about worktrees: if the picked branch is already checked out in another worktree, it hands off to that worktree rather than failing with git's "already checked out" error. `perch br <branch>` is the one that won't, since it promises a checkout here:

```
error: feature is checked out at ~/dev/worktrees/repo/feature; run `perch feature` to go there
```

### Shell integration (required for `cd`)

A child process can't change its parent shell's directory. Worktree commands print their target path on stdout; a small shell function reads that and runs `cd` for you.

```sh
perch shell install
```

This reads your shell from `$SHELL` and adds one line to its startup file, then tells you which file it changed. Open a new shell, or `source` that file, to pick it up. Running it again finds the line and changes nothing.

| Shell | File | Line |
| ----- | ---- | ---- |
| bash | `~/.bashrc` | `eval "$(perch shell init bash)"` |
| fish | `~/.config/fish/conf.d/perch.fish` (or under `$XDG_CONFIG_HOME`) | `perch shell init fish \| source` |
| zsh | `~/.zshrc` (or `$ZDOTDIR/.zshrc`) | `eval "$(perch shell init zsh)"` |

`perch shell init <shell>` prints the wrapper script, which is built into the binary, so the wrapper is always the one that matches the `perch` you have. To set it up by hand, add the line from the table yourself.

Upgrading from a copied wrapper? Remove the old `source ~/.config/perch/perch.sh` (or `perch.fish`) line and the `~/.config/perch/` directory, so only the built-in wrapper loads.

On macOS, Terminal and iTerm2 start bash as a login shell, which reads `~/.bash_profile` and not `~/.bashrc`. Make sure your `~/.bash_profile` sources `~/.bashrc`.

fish reads `conf.d` before `config.fish`, so `perch` has to be on your `PATH` by then. `fish_add_path ~/.local/bin` (or Homebrew's `brew shellenv` in an earlier `conf.d` file) does that; a `set -gx PATH` in `config.fish` comes too late.

On zsh the line has to come **after** `compinit`, which is why `perch shell install` appends it to the end of the file. The wrapper registers the `br` and `wt` completions as it defines those functions, and `compinit` has to have run for it to do so — load it earlier and the two shortcuts work but don't complete.

Without the wrapper, `perch wt foo` still creates / finds the worktree and prints its path — you'd just `cd` there manually.

### `br` and `wt` shortcuts

Loading the wrapper also defines `br` and `wt`, so the two verbs are reachable without typing `perch` first:

```sh
wt feature      # perch wt feature
wt rm .         # perch wt rm .
br main         # perch br main
```

They call the `perch` function rather than the binary, so the `cd` hand-off comes with them.

[broot](https://dystroy.org/broot) also installs a `br` function, and whichever is sourced last wins. Set `PERCH_NO_SHORTCUTS` to any non-empty value *before* the `perch shell init` line to leave both names alone:

```sh
# zsh and bash
PERCH_NO_SHORTCUTS=1
eval "$(perch shell init zsh)"
```

```fish
# fish
set -gx PERCH_NO_SHORTCUTS 1
perch shell init fish | source
```

It covers the completions too, so nothing offers branch names for someone else's `br` — perch never claims either name unless it also defines it. `just install-completions` won't take a name it doesn't already own either: where a `br` or `wt` completion file is already there, it says so and leaves it.

## Shell Completions

Tab completions are available for zsh, bash, and fish, and cover `br` and `wt` as well as `perch`. They offer every branch the command would accept in that position — including branches that exist only on the remote, which the picker lists and a bare `perch <name>` will check out.

```sh
just install-completions
```

This installs the appropriate completion script for your current shell. From a release tarball, the same scripts are in its `completions/` directory:

| Shell | File | Destination |
| ----- | ---- | ----------- |
| zsh | `_perch` | `~/.zsh/completions/_perch` |
| bash | `perch.bash` | `~/.local/share/bash-completion/completions/perch` |
| fish | `perch.fish` | `~/.config/fish/completions/perch.fish` |

bash and fish autoload completions by command name, so `br` and `wt` need the installed file to exist under their own names too — `just install-completions` does this for you:

```sh
# bash
ln -s perch ~/.local/share/bash-completion/completions/br
ln -s perch ~/.local/share/bash-completion/completions/wt

# fish
ln -s perch.fish ~/.config/fish/completions/br.fish
ln -s perch.fish ~/.config/fish/completions/wt.fish
```

Plain `ln -s`, not `ln -sf`: if one of those names is already taken, the link should fail rather than replace whatever owns it. `install-completions` behaves the same way and tells you which name it left alone.

zsh needs no links — it claims completions by name at `compinit` time, and `_perch` deliberately claims only `perch`.

Completing `br` and `wt` needs the [shell integration](#br-and-wt-shortcuts) as well, in every shell. Perch completes a shortcut only while that name still resolves to the function its wrapper defined, and it stands down per name — take `br` for something else and `wt` is unaffected. Install the completions alone and only `perch` completes, which is the honest answer, since without the wrapper the shortcuts don't exist.

zsh and bash re-read that on every completion. fish decides as its completion file loads, which is the first time you complete one of the three names — so a `br` claimed *after* that, later in the same session, is the one case fish keeps answering for. `complete -e -c br` clears it. fish's `--wraps` is what lets one set of rules serve all three names, and it offers no hook to re-check per keystroke.

For zsh, make sure `~/.zsh/completions` is in your `fpath` before `compinit`:

```sh
fpath=(~/.zsh/completions $fpath)
autoload -Uz compinit && compinit
```

## Cleaning up stale branches

After a switch, `perch` offers to delete branches that have outlived their purpose — those whose work has landed on your default branch, and those whose upstream has been deleted, which only a missing plain ref under `refs/remotes/` shows. Nothing is judged against the worktree you happen to be standing in: the default branch is the yardstick. A branch you just created and haven't committed to isn't offered, unless you cut it from a default branch that was itself ahead of or behind its remote, in which case it borrows that branch's position and can be — see [ADR 0002](docs/adr/0002-staleness-is-anchored-to-the-default-branch.md) for why no amount of ref-reading tells the two apart. A branch checked out in another worktree appears here too, annotated with the worktree that holds it; deleting it removes that worktree as well:

```
? Delete stale branches (space to toggle, →/← all/none)
  > [ ] chore/deps       (+ worktree ●)
    [ ] fix/typo
    [ ] spike/abandoned  ↑
```

The markers mean the same thing as in `wt rm`: `●` for a worktree with uncommitted changes, `◆` for one with initialized submodules, `↑` for commits that aren't merged anywhere — the case where a branch's remote was deleted while it still held unpushed work. `(+ worktree, missing)` marks a leftover registration whose directory is already gone. Every deletion reports itself, naming the path of any worktree that was removed.

A branch that landed by squash, rebase, or merge commit draws no `↑`, and is deleted without being asked about. Git may consider it unmerged — after a squash or rebase its commits are nowhere in your default branch under those hashes, and after a merge commit your local default may not have been pulled — but its work is there, so the warning would name commits nothing can lose. `perch` proves that for itself, locally, against your default branch or, where that hasn't been pulled, its remote counterpart: either it already reaches the branch's tip, or it carries the branch's patch (git's own test, the one `git rebase` uses to drop redundant commits), or the files the branch touched now read identically there. It only ever *removes* a warning — a branch it can't prove keeps its marker, and one whose proof it can't establish at all is treated as holding unique work. See [ADR 0005](docs/adr/0005-proof-of-equivalence-is-a-license.md).

## Configuration

Hold branches back from the "delete merged branches" prompt by adding them to your Git config:

```sh
git config --add perch.keep develop
git config --add perch.keep staging
```

### Build caches for new worktrees

A new worktree starts with no build output, so its first build starts from zero. List paths, relative to the repository root, to clone from the main checkout into each worktree `perch wt` creates:

```sh
git config --add perch.copy target
git config --add perch.copy node_modules
```

Nothing is cloned unless you list it. To cover every repository, add the entries with `--global` instead: a path a repository doesn't have is skipped silently, a repository's own entries add to the global ones, and a path listed in both is cloned once.

Each path is cloned copy-on-write (APFS `clonefile` on macOS, reflinks on Linux btrfs and XFS), so it takes almost no disk space until a file in it changes. Symlinks are cloned as links. `du` counts a clone at full size; `df` shows what it really cost. Cloning happens before the `created` hook fires, and never when `perch wt` switches into a worktree that already exists.

`perch` never falls back to a byte-for-byte copy. Where a path can't be cloned, because the filesystem can't clone or the worktree sits on another volume, it is skipped with a warning and creation carries on. A path missing from the main checkout is skipped silently. One already in the new worktree, because it is tracked, is left alone with a warning, and one outside the repository (`..`, absolute) is rejected with a warning.

### Worktree hooks

Run a shell command when a worktree is created or removed — to open it in an editor, register it with a session manager, or forget it again when it goes:

```sh
git config perch.hook.created 'my-editor open "$PERCH_WORKTREE"'
git config perch.hook.removed 'my-editor forget "$PERCH_WORKTREE"'
```

Each command runs via `sh -c` from the main checkout, with:

| Variable | Value |
| -------- | ----- |
| `PERCH_BRANCH` | The worktree's branch, empty for a detached one |
| `PERCH_EVENT` | `created` or `removed` |
| `PERCH_MAIN` | Absolute path of the main checkout |
| `PERCH_WORKTREE` | Absolute path of the worktree the event is about |

`--hook-env PERCH_KEY=VALUE` adds a variable to the environment of every hook the run fires, `created` and `removed` alike, and to nothing else. It goes before the command word or after `wt new`, and repeats for more than one. The key must start with `PERCH_`, so it can never set `PATH`, `BASH_ENV`, or anything else the hook's shell reads, and can't start with `PERCH_INTERNAL_`, which perch keeps for itself. `VALUE` can be empty, and the variables above win over a clashing key.

`created` fires the moment the worktree exists, before the stale-branch prompt. `removed` fires once per worktree, only after one is actually gone — so the path it names no longer exists on disk. Both cover every route: `removed` fires for a worktree taken along by the stale-branch cleanup just as it does for `wt rm`, since a hook mirrors what happened to the repo rather than which command you typed.

A hook is told what happened; it is never asked. It cannot refuse a removal or license a forcing, and a non-zero exit is warned about and otherwise ignored. Its stdout is re-emitted on stderr, since stdout carries the path the shell wrapper `cd`s into; its stderr passes through. Set `PERCH_NO_HOOKS=1` — or any non-empty value — to turn hooks off for a run. See [ADR 0003](docs/adr/0003-hooks-are-told-never-asked.md) for the reasoning.

## License

MIT — see [LICENSE](LICENSE).
