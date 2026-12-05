# Perch reads the config git acts on

`GIT_CONFIG` names a file that `git config` reads in place of every other, and that no other git command reads at all. Perch decides which remote to fetch, which upstream to delete, and which server proves a branch landed from `git config`, then acts through `fetch`, `push`, and `ls-remote`, which ignore it. With `GIT_CONFIG` set, those two disagreed: a switch fast-forwarded from a remote the branch did not track, a removal refused a branch its server held, and a proven delete left its upstream for a later branch of the same name. Each read had to remember to clear the variable, and three once did not. Every `git` perch starts now goes through `git_cmd`, which clears `GIT_CONFIG`, and `tests/source.rs` fails on a `git` started any other way.

## Considered options

- **Clearing it per read** — leave `GIT_CONFIG` alone except in the reads that decide a ref. Rejected: it is the rule that kept being forgotten, and nothing tells a new read it needs it.
- **A config helper with an allowlist** — route config reads through one helper that clears it, and let perch's own keys keep reading the `GIT_CONFIG` file. Rejected: two kinds of config read, a list of keys to keep current, and a check that has to tell them apart, all to preserve a variable no git command but `git config` honours.
- **Clearing it at start-up** — remove it from perch's own environment. Rejected: changing the environment is `unsafe` under edition 2024, and it would hide `GIT_CONFIG` from perch's hooks, which run the user's commands rather than perch's reads.

## Consequences

- **`perch.*` keys follow the same rule.** `perch.keep`, `perch.copy`, and `perch.hook.*` are read from the config in force, so one set with `git config` while `GIT_CONFIG` named a file lands in that file and does not apply. One set before `GIT_CONFIG` was, which the old behaviour lost, now keeps applying. Either way the cost is small: a lost `perch.keep` puts a branch on the cleanup prompt, where the user still decides.
- **Git's own hooks do not see it.** A hook git fires from a command perch started, such as `post-checkout` after `wt new`, runs without `GIT_CONFIG`. Perch's own hooks run under `sh` with perch's environment and still see it.
- **Explicit sources behave as before.** A `--file` read wins over `GIT_CONFIG`, so reclamation's records never depended on it. A `--blob` or `--local` read fails outright beside it, which is why the `.gitmodules` reads and the branch config clean-up already cleared it themselves.
- **The check is a text match.** `tests/source.rs` allows `Command::new("git")` once, inside `git_cmd`. A `git` started through a constant or a variable would pass it, so the rule still belongs in review; the check catches the call written the obvious way.
