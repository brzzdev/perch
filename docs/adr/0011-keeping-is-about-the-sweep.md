# Keeping is about the sweep

`perch.keep` exists to hold a branch back from the merged-branch cleanup prompt: `develop` and `staging` land in the anchor constantly and are not finished with. That is one job, and it is a good one, so *Kept* is a property of the sweep alone, and nothing else reads it.

## Considered options

- **A *Pinned* section** — hoist kept branches to the top of every navigation picker, list them whether or not they existed anywhere, and draw the ones that existed nowhere as inert `absent` rows. Dropped: it protected nothing, because a kept branch was always removable by name, and a picker section that exists to say "this branch matters" is decoration for a fact the user already knows.
- **Greying *Kept* rows in `br rm`'s picker**, as [ADR 0009](./0009-branch-removal-earns-a-subverb.md) first had it. Dropped: a kept branch was already removable by name, so disabling its row bought a confirmation step, not safety.

## Consequences

- **The *Pinned* section is gone, and the picker has only the two headings that say where a branch lives.** *Local* and *Remote* are facts about a branch; *Pinned* was a fact about the config, which is why it needed a whole *Availability* judgement to answer "and where is this one, then?" — a question the other two headings answer by existing. Removing it removes that judgement with it.
- **A branch that exists nowhere is no longer listed.** *Absent* leaves the glossary; the only rows are branches git can name. A row a *Verb* can't act on is still greyed rather than hidden, as [ADR 0008](./0008-one-list-whichever-verb-is-picking.md) has it, but a branch with no ref is not a row at all.
- **`br rm` no longer treats a *Kept* branch specially.** Held branches stay disabled, because git genuinely refuses those.
- **Deleting `main` from `br rm`'s picker is now possible.** It always was by name, and the local default branch is a branch like any other: what goes is the local ref, while `origin/main` keeps the commits. Recovering it is a checkout, not a fetch — `git fetch` writes `refs/remotes` and never recreates a deleted `refs/heads/main`, whereas the branch is listed under *Remote* and `perch main` checks it out again as a local branch tracking `origin/main`. The remote default is still never offered for upstream deletion, which is where the irreversible half lives.
- **`perch.keep` keeps its config key, its layering, and its one meaning.** A user who set it to hold `develop` back from the sweep still has exactly that, which is what the README always documented it as.
