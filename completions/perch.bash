# What the command will accept at the position given — asked of the binary,
# which answers for the position it is handed: worktree names after `wt rm`,
# and everywhere else the branches, minus the words its own match arm eats
# first. It sees remote-only branches, which the `git branch` this replaced
# could not. `command` skips the shell wrapper: it is a function here, and it
# would `cd` the interactive shell on a single-line answer.
_perch_offers() {
  command perch "${_perch_global_options[@]}" "$@" --complete 2>/dev/null
}

# Fills COMPREPLY from the newline-separated candidates on stdin, keeping the
# ones $cur is a prefix of.
#
# Git permits `$`, backticks and `${IFS}` in a ref name, so a branch can be
# named `$(…)`. Whoever can push to a repo you fetch chooses that name, and it
# reaches here as an ordinary candidate, so this has to stay literal text at two
# separate moments:
#
# Reading it. Deliberately not `compgen -W`, which expands its word list —
# command substitution included — before matching against it, so merely
# offering such a branch ran it. Reading line by line evaluates nothing. Lines
# are the unit rather than words because a worktree directory may hold spaces
# where a branch never can, and `IFS=` keeps them intact.
#
# Inserting it. `printf %q` because bash puts a match on the command line
# exactly as given, leaving the quoting to whoever wrote the completion — so an
# unescaped candidate is a command substitution again the moment Enter follows
# TAB. zsh and fish escape on insertion themselves, which is why only this file
# has to. Ordinary names come back unchanged.
#
# What escaping costs is that the word on the command line stops being the name.
# Where several candidates share a prefix, bash inserts that prefix and TAB
# again arrives with `$cur` in escaped spelling — `feat\&` for `feat&one` and
# `feat&two` — which no raw name starts with, so a second TAB would answer
# nothing and completion would dead-end where it should narrow. `$cur` is
# therefore matched against both spellings: the raw one the user types, and the
# escaped one the previous TAB left behind. Both are comparisons, evaluating
# nothing.
_perch_reply() {
  local cur=$1 candidate escaped
  while IFS= read -r candidate; do
    [[ -n "$candidate" ]] || continue
    escaped=$(printf '%q' "$candidate")
    if [[ "$candidate" == "$cur"* || "$escaped" == "$cur"* ]]; then
      COMPREPLY+=("$escaped")
    fi
  done
}

# True while a removal still wants its one target. `wt rm --` closes option
# parsing, so the following word counts as the target even when it begins with
# `-`; `br rm` rejects that spelling. Takes the verb, then the words already
# typed after `rm`.
_perch_rm_wants_target() {
  local verb=$1 word reads_options=1
  shift
  for word in "$@"; do
    if (( reads_options )) && [[ "$word" == -- ]]; then
      if [[ "$verb" == wt ]]; then
        reads_options=0
      else
        return 1
      fi
    elif (( reads_options )) && [[ "$word" == -* ]]; then
      continue
    else
      return 1
    fi
  done
  return 0
}

# Prints a word as typed with its quoting removed, without evaluating it: a
# whole-word '…' or "…" is unwrapped, otherwise backslashes are dropped, and an
# unquoted `~` or `~/` stands for $HOME. `~user` is left as typed.
_perch_dequote() {
  local word=$1
  case "$word" in
    \'*\' | \"*\") word="${word:1:${#word}-2}" ;;
    \~ | \~/*) word="${word:1}"; word="$HOME${word//\\/}" ;;
    *) word="${word//\\/}" ;;
  esac
  printf '%s' "$word"
}

# Readline splits words at COMP_WORDBREAKS, `=` and `:` among them, so
# `--hook-env K=V` arrives as `--hook-env K = V`. The rules read the words with
# whatever no whitespace separated in the line joined back up; bash still
# replaces only readline's last fragment, so the replies lose the part of the
# current word that came before it.
_perch_completions() {
  local -a typed=()
  local line="${COMP_LINE-${COMP_WORDS[*]}}" word gap i fragment_prefix=
  for (( i = 0; i <= COMP_CWORD; i++ )); do
    word="${COMP_WORDS[i]}"
    gap="${line%%[![:space:]]*}"
    line="${line#"$gap"}"
    if (( i > 0 )) && [[ -z "$gap" ]]; then
      (( i == COMP_CWORD )) && fragment_prefix="${typed[${#typed[@]}-1]}"
      typed[${#typed[@]}-1]+="$word"
    else
      typed+=("$word")
    fi
    line="${line#"$word"}"
  done

  _perch_complete_words "${typed[@]}"
  if [[ -n "$fragment_prefix" ]]; then
    COMPREPLY=("${COMPREPLY[@]#"$fragment_prefix"}")
  fi
}

# Completes the last of the given words, which are the whole command line.
_perch_complete_words() {
  local -a typed=("$@")

  # `br` and `wt` are the shell wrapper's shorthand for `perch br` and `perch wt`,
  # so every rule below reads a word list with the verb spelled out. One offset
  # is all that separates the three names.
  local -a cmdline
  local pos name="${typed[0]##*/}"
  case "$name" in
    br | wt)
      # The registration below was made when this file loaded, and a name can be
      # taken back after that. Re-read it here, where completion actually runs.
      _perch_owns "$name" || return
      cmdline=(perch "$name" "${typed[@]:1}")
      pos=${#typed[@]}
      ;;
    *)
      cmdline=("${typed[@]}")
      pos=$(( ${#typed[@]} - 1 ))
      ;;
  esac

  # Set aside the global options ahead of the command word, so positions below
  # count from it and the binary still answers for the same run.
  local -a _perch_global_options=()
  while (( pos > 2 )) && [[ "${cmdline[1]}" == -C || "${cmdline[1]}" == --hook-env ]]; do
    _perch_global_options+=("${cmdline[1]}" "$(_perch_dequote "${cmdline[2]}")")
    cmdline=("${cmdline[0]}" "${cmdline[@]:3}")
    (( pos -= 2 ))
  done

  if (( pos == 2 )); then
    case "${cmdline[1]}" in
      -C)
        # bash 3.2 has no `compopt`, so escape the candidates here instead.
        local filenames=1 directory
        compopt -o filenames 2>/dev/null || filenames=0
        COMPREPLY=()
        while IFS= read -r directory; do
          (( filenames )) || printf -v directory '%q' "$directory"
          COMPREPLY+=("$directory")
        done < <(compgen -d -- "${cmdline[pos]}")
        return
        ;;
      --hook-env) return ;;
    esac
  fi

  local cur="${cmdline[pos]}"
  local prev="${cmdline[pos-1]}"
  local verb="${cmdline[1]}"
  local subverb="${cmdline[2]}"

  if [[ "$verb" == "br" && "$subverb" == "rm" ]] && (( pos >= 3 )); then
    COMPREPLY=()
    if _perch_rm_wants_target br "${cmdline[@]:3:pos-3}"; then
      _perch_reply "$cur" < <(printf '%s\n' --upstream --force; _perch_offers br rm)
    else
      _perch_reply "$cur" < <(printf '%s\n' --upstream --force)
    fi
    return
  fi

  if [[ "$verb" == "wt" && "$subverb" == "prune" ]] && (( pos >= 3 )); then
    COMPREPLY=()
    local used=" ${cmdline[*]:3:pos-3} "
    local -a prune_options=()
    [[ "$used" == *" --dry-run "* ]] || prune_options+=(--dry-run)
    [[ "$used" == *" -f "* || "$used" == *" --force "* ]] || prune_options+=(--force)
    _perch_reply "$cur" < <(printf '%s\n' "${prune_options[@]}")
    return
  fi

  if [[ "$verb" == "wt" && "$subverb" == "rm" ]] && (( pos >= 3 )); then
    if _perch_rm_wants_target wt "${cmdline[@]:3:pos-3}"; then
      COMPREPLY=()
      _perch_reply "$cur" < <(_perch_offers wt rm)
    fi
    return
  fi

  if [[ "$verb" == "wt" ]] && (( pos >= 2 )); then
    local -a wt_words=("${cmdline[@]:2:pos-2}")
    local word reads_options=1 positionals=0 has_no_switch=0
    for word in "${wt_words[@]}"; do
      if (( reads_options )) && [[ "$word" == "--" ]]; then
        reads_options=0
      elif (( reads_options )) && [[ "$word" == "--no-switch" ]]; then
        has_no_switch=1
      elif (( reads_options && positionals == 0 )) &&
        [[ "$word" == "list" || "$word" == "ls" || "$word" == "new" ||
          "$word" == "prune" || "$word" == "remove" || "$word" == "rm" ]]; then
        return
      else
        (( positionals += 1 ))
      fi
    done

    COMPREPLY=()
    if (( positionals == 0 )); then
      if (( reads_options )); then
        _perch_reply "$cur" < <(printf '%s\n' ls new prune rm; _perch_offers wt "${wt_words[@]}")
      else
        _perch_reply "$cur" < <(_perch_offers wt "${wt_words[@]}")
      fi
    elif (( positionals == 1 )); then
      _perch_reply "$cur" < <(_perch_offers wt "${wt_words[@]}")
    fi
    if (( reads_options && ! has_no_switch && positionals <= 2 )); then
      _perch_reply "$cur" < <(printf '%s\n' --no-switch)
    fi
    return
  fi

  # `--` ends parsing, but only where the grammar still has a branch left to
  # read: `perch --`, `perch br --`, `perch wt --`. Past `perch wt ls`, or a
  # branch the grammar has already taken, no further word is accepted.
  if [[ "$prev" == "--" ]]; then
    if (( pos == 2 )) ||
      { (( pos == 3 )) && [[ "$verb" == "br" || "$verb" == "wt" ]]; } ||
      { (( pos == 4 )) && [[ "$verb" == "wt" && "$subverb" == "--no-switch" ]]; }; then
      # The `--` is the position: it eats nothing at any of the three levels,
      # so one question answers for all of them.
      COMPREPLY=()
      _perch_reply "$cur" < <(_perch_offers --)
    fi
    return
  fi

  case "$pos" in
    1)
      COMPREPLY=()
      _perch_reply "$cur" < <(printf '%s\n' -C --hook-env br shell wt; _perch_offers)
      ;;
    # Only the command words read a second word. `perch <branch>` has taken its
    # target by here, and refuses any word after it.
    2)
      COMPREPLY=()
      if [[ "$verb" == "br" ]]; then
        _perch_reply "$cur" < <(printf '%s\n' rm; _perch_offers br)
      elif [[ "$verb" == "shell" ]]; then
        _perch_reply "$cur" < <(printf '%s\n' init install)
      fi
      ;;
    3)
      COMPREPLY=()
      if [[ "$verb" == "shell" && "$subverb" == "init" ]]; then
        _perch_reply "$cur" < <(printf '%s\n' bash fish zsh)
      fi
      ;;
  esac
}

complete -F _perch_completions perch

# Claim a shortcut name only while it is still ours. Nothing about perch's own
# state can answer that: the completions install without the wrapper, and a
# `br` the wrapper did define can be replaced afterwards by anything sourced
# later — broot ships one. So ask the shell what the name resolves to *now*.
# This file is autoloaded on first use, well after any rc has finished, so the
# answer here is the current one.
_perch_owns() {
  case "$(declare -f "$1" 2>/dev/null)" in
    *"perch $1 \"\$@\""*) return 0 ;;
    *) return 1 ;;
  esac
}

for _perch_shortcut in br wt; do
  if _perch_owns "$_perch_shortcut"; then
    complete -F _perch_completions "$_perch_shortcut"
  fi
done
unset _perch_shortcut
