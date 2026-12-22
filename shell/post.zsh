# lig: report the ZLE edit buffer to the lig PTY and accept insertions from it.
if [[ -o interactive && -z "$LIG_DISABLE" && -n "$LIG_TTY" && "$LIG_TTY" == "$TTY" ]] && (( ! ${+_lig_loaded} )); then
  typeset -g _lig_loaded=1 _lig_last=
  # Where messages go: the terminal, or under lig mosh a file lig reads over ssh (mosh drops them).
  typeset -g _lig_out=${LIG_OUT:-$TTY}
  unset LIG_OUT
  # Only this shell speaks to lig: a child that inherits its hooks has another pid, as the
  # zpty one zsh-autosuggestions' completion strategy runs ($$ stays the parent's there).
  builtin zmodload zsh/system 2>/dev/null
  typeset -g _lig_pid=${sysparams[pid]}

  _lig_report() {
    [[ ${sysparams[pid]} == $_lig_pid ]] || return 0
    builtin emulate -L zsh
    local msg
    # No popup during history browsing or zsh's own completion: those keys stay with zsh.
    # Only zsh's own expand widgets: zsh-abbr's Space runs abbr-expand-and-insert (#86).
    if (( ${ISEARCHMATCH_ACTIVE:-0} )) || [[ $KEYMAP == (vicmd|menuselect) ]] || [[ -n $PREBUFFER ]] \
        || [[ $LASTWIDGET == (*history*|*beginning-search*|up-line*|down-line*|*-search-*|*complete*|(.|)expand-*|_expand_*|list-expand|menu-*) ]]; then
      msg=$'\e]6973;H\a'
    else
      # Mask control chars so they can't end the OSC; replacing keeps $CURSOR valid.
      msg=$'\e]6973;B;'"${CURSOR};${BUFFER//[$'\a\e']/ }"$'\a'
    fi
    [[ $msg == $_lig_last ]] && return
    _lig_last=$msg
    builtin print -rn -- "$msg" >>$_lig_out
  }
  _lig_line_init() { _lig_last=; _lig_report }
  _lig_line_finish() {
    [[ ${sysparams[pid]} == $_lig_pid ]] || return 0
    _lig_last=
    _lig_ask_cancel
    _lig_ran=$BUFFER
    builtin print -rn -- $'\e]6973;F\a' >>$_lig_out
  }

  # lig sends: ESC [9147~ <delete>;<back>;<text> US <the line left of the cursor, as lig saw it> BEL
  _lig_insert() {
    builtin emulate -L zsh
    local c payload=
    while builtin read -k 1 c; do
      [[ $c == $'\a' ]] && break
      payload+=$c
    done
    local del=${payload%%;*}
    payload=${payload#*;}
    local back=${payload%%;*}
    local text=${payload#*;}
    local seen=${text#*$'\x1f'}
    text=${text%%$'\x1f'*}
    # The line changed since lig saw it (over lig ssh, a report can come late): say so, change nothing.
    if [[ $LBUFFER != "$seen" ]]; then
      builtin print -rn -- $'\e]6973;J\a' >>$_lig_out
      return
    fi
    (( del > 0 )) && LBUFFER=${LBUFFER[1,-del-1]}
    LBUFFER+=$text
    (( back > 0 )) && (( CURSOR -= back ))
    _lig_last=
    # zsh-autosuggestions: drop the stale suggestion and fetch a fresh one.
    unset POSTDISPLAY
    # `if`, not `&&`: a widget that returns non-zero beeps.
    if (( ${+functions[_zsh_autosuggest_fetch]} )); then _zsh_autosuggest_fetch; fi
  }
  # zsh-autosuggestions' widget wrapper would restore the old suggestion mid-read. The plugin
  # sets its defaults only if the list doesn't exist, so a plugin loaded later (zinit's turbo
  # mode) would get lig's entry alone and wrap the widgets it shouldn't: give it its defaults.
  (( ${+ZSH_AUTOSUGGEST_IGNORE_WIDGETS} )) || typeset -ga ZSH_AUTOSUGGEST_IGNORE_WIDGETS=(
    'orig-*' beep run-help set-local-history which-command yank yank-pop 'zle-*'
  )
  ZSH_AUTOSUGGEST_IGNORE_WIDGETS+=(_lig_insert)

  # Generators need the shell's cwd and PATH; aliases, functions and exported variables sent on change (split by \x1e).
  typeset -g _lig_aliases= _lig_functions= _lig_vars= _lig_builtins_sent= _lig_ran= _lig_histfile=
  _lig_precmd() {
    local ret=$?
    [[ ${sysparams[pid]} == $_lig_pid ]] || return ret
    builtin emulate -L zsh
    # The line that just ran, and how it ended (for lig's history).
    if [[ -n $_lig_ran ]]; then
      builtin print -rn -- $'\e]6973;E;'"$ret;${_lig_ran//[$'\a\e']/ }"$'\a' >>$_lig_out
      _lig_ran=
    fi
    builtin print -rn -- $'\e]6973;C;'"${PWD//[$'\a\e']/}"$'\a'$'\e]6973;P;'"${PATH//[$'\a\e']/}"$'\a' >>$_lig_out
    # Where zsh keeps its history, for lig's to start from: HISTFILE isn't exported.
    if [[ -n $HISTFILE && ${HISTFILE:a} != $_lig_histfile ]]; then
      _lig_histfile=${HISTFILE:a}
      builtin print -rn -- $'\e]6973;L;zsh;'"${_lig_histfile//[$'\a\e']/}"$'\a' >>$_lig_out
    fi
    local k
    local -a pairs
    for k in ${(k)aliases}; do pairs+=("$k=${aliases[$k]}"); done
    local a=${(pj:\x1e:)pairs}
    a=${a//[$'\a\e']/}
    if [[ $a != $_lig_aliases ]]; then
      _lig_aliases=$a
      builtin print -rn -- $'\e]6973;A;'"$a"$'\a' >>$_lig_out
    fi
    if [[ -z $_lig_builtins_sent ]]; then
      _lig_builtins_sent=1
      builtin print -rn -- $'\e]6973;K;'"${(pj:\x1e:)${(@k)builtins:#[^a-z]*}}"$'\a' >>$_lig_out
    fi
    local f=${(pj:\x1e:)${(k)functions:#[_+.-]*}}
    if [[ $f != $_lig_functions ]]; then
      _lig_functions=$f
      builtin print -rn -- $'\e]6973;N;'"${f//[$'\a\e']/}"$'\a' >>$_lig_out
    fi
    local -a vars
    for k in ${(k)parameters[(R)*export*]}; do [[ $k == _ ]] || vars+=("$k=${(P)k}"); done
    local v=${(pj:\x1e:)vars}
    v=${v//[$'\a\e']/}
    if [[ $v != $_lig_vars ]]; then
      _lig_vars=$v
      builtin print -rn -- $'\e]6973;V;'"$v"$'\a' >>$_lig_out
    fi
    # Prompts after this hook (starship…) still see the command's status.
    return ret
  }
  # First, to see the command's own $? (other hooks' commands would change it).
  precmd_functions=(_lig_precmd ${precmd_functions:#_lig_precmd})

  builtin autoload -Uz add-zle-hook-widget
  builtin zmodload zsh/zleparameter 2>/dev/null
  # Run widget $2 on ZLE hook $1. When another widget already wraps the hook's dispatcher
  # (fast-syntax-highlighting does, after history-substring-search hooked zle-line-finish),
  # add-zle-hook-widget would make that widget call itself without end: chain onto it instead.
  _lig_hook() {
    local hook=zle-$1
    if [[ -z ${widgets[$hook]-} || ${widgets[$hook]} == user:azhw:$hook ]]; then
      add-zle-hook-widget $1 $2
      return
    fi
    builtin zle -A $hook _lig_prev_$hook
    builtin eval "_lig_chain_$hook() { $2; builtin zle _lig_prev_$hook -- \"\$@\" }"
    builtin zle -N $hook _lig_chain_$hook
  }
  _lig_hook line-init _lig_line_init
  _lig_hook line-pre-redraw _lig_report
  _lig_hook line-finish _lig_line_finish
  builtin zle -N _lig_insert
  builtin bindkey -M emacs '\e[9147~' _lig_insert
  builtin bindkey -M viins '\e[9147~' _lig_insert
  builtin bindkey -M vicmd '\e[9147~' _lig_insert

  # lig asks with ESC [9148~ what Tab would offer (behavior.completers = ["shell"]). The
  # completion runs in a forked shell, in a zpty where vared stands in for the line editor, so
  # a slow completer (one that reaches a host over ssh) never holds up typing; the answer is
  # sent when it comes. Asking about another line kills the work for the previous one.
  typeset -ga _lig_matches
  typeset -g _lig_ask_fd= _lig_ask_pid= _lig_ask_line= _lig_ask_buf= _lig_ask_cursor= _lig_in_worker=
  _lig_compadd() {
    # Queries (-O, -A, -D) are zsh's own business.
    if (( ${@[(I)-[OAD]*]} )); then builtin compadd "$@"; return; fi
    local -a hits shown
    local display= i
    for (( i = 1; i <= $#; i++ )); do
      [[ ${@[i]} == -d ]] && display=${@[i+1]}
      [[ ${@[i]} == -d?* ]] && display=${@[i]#-d}
    done
    builtin compadd -A hits "$@"
    [[ -n $display ]] && shown=( "${(@P)display}" )
    # -A gives the matches quoted as zsh would insert them; lig quotes what it inserts itself.
    for (( i = 1; i <= $#hits; i++ )); do _lig_matches+=( "${(Q)hits[i]}"$'\t'"${shown[i]}" ); done
    builtin compadd "$@"
  }
  _lig_quiet() { compstate[insert]=''; compstate[list]=''; }
  _lig_complete() {
    [[ -n $_lig_in_worker ]] || return 0
    _lig_matches=()
    if (( $+functions[_main_complete] )); then
      local -a comppostfuncs=( _lig_quiet )
      compadd() { _lig_compadd "$@" }
      _main_complete
      builtin unfunction compadd
    fi
  }
  # Not named *complete*: _lig_report would take the next prompt for zsh's own menu.
  builtin zle -C _lig_capture_matches complete-word _lig_complete
  # Tab in the worker: complete where the cursor was, then print the matches between NULs.
  _lig_capture() {
    CURSOR=$_lig_ask_cursor
    builtin zle _lig_capture_matches
    command stty -onlcr -ocrnl </dev/tty 2>/dev/null
    # The newline ends a line-wise read of it.
    builtin print -r -- $'\0'"${(pj:\x1e:)_lig_matches}"$'\0'
  }
  builtin zle -N _lig_capture
  _lig_worker() {
    _lig_in_worker=1
    builtin bindkey '^I' _lig_capture
    # vared's completion is for a variable's value; complete as on a command line instead.
    builtin autoload +X _complete
    functions[_lig_vared_complete]=$functions[_complete]
    _complete() { builtin unset 'compstate[vared]'; _lig_vared_complete "$@" }
    vared _lig_ask_buf
  }
  # A completer that waits for input (ssh asking for a password or about a new host key) has
  # nobody to answer it on the zpty: past the deadline (lig's behavior.generator_timeout_ms, in
  # seconds) the answer is empty.
  typeset -g _lig_ask_timeout=${LIG_SHELL_ASK_TIMEOUT:-5}
  builtin unset LIG_SHELL_ASK_TIMEOUT
  _lig_ask_run() {
    builtin zmodload zsh/zpty zsh/zselect zsh/datetime 2>/dev/null || return
    # Cancelled: the zpty is in a session of its own, so take it down by name; that hangs up
    # its terminal, which ends the completer's commands too.
    builtin trap 'builtin zpty -d _lig_w 2>/dev/null; builtin exit 1' TERM HUP
    local out= chunk
    local deadline=$(( EPOCHREALTIME + _lig_ask_timeout ))
    builtin zpty _lig_w _lig_worker || return
    builtin zpty -w -n _lig_w $'\t'
    while (( EPOCHREALTIME < deadline )); do
      if builtin zpty -r -t _lig_w chunk; then
        out+=$chunk
        [[ $out == *$'\0'*$'\0'* ]] && break
      else
        builtin zselect -t 5
      fi
    done
    builtin zpty -d _lig_w
    [[ $out == *$'\0'*$'\0'* ]] || return 0
    out=${out#*$'\0'}
    builtin print -rn -- "${out%%$'\0'*}"
  }
  _lig_ask_cancel() {
    [[ -n $_lig_ask_fd ]] || return 0
    builtin zle -F $_lig_ask_fd 2>/dev/null
    builtin exec {_lig_ask_fd}<&-
    # With job control the worker leads its own process group: that takes its children too.
    if [[ -n $_lig_ask_pid ]]; then
      builtin kill -TERM -$_lig_ask_pid 2>/dev/null || builtin kill -TERM $_lig_ask_pid 2>/dev/null
    fi
    _lig_ask_fd= _lig_ask_pid= _lig_ask_line=
  }
  _lig_ask_done() {
    local fd=$1 out=
    builtin zle -F $fd
    [[ -z $2 || $2 == hup ]] && IFS= builtin read -rd '' -u $fd out
    builtin exec {fd}<&-
    [[ $fd == $_lig_ask_fd ]] || return 0
    # A broken pipe is no answer: say nothing, and lig asks again.
    if [[ -n $2 && $2 != hup ]]; then
      _lig_ask_fd= _lig_ask_pid= _lig_ask_line=
      return 0
    fi
    local line=$_lig_ask_line
    _lig_ask_fd= _lig_ask_pid= _lig_ask_line=
    builtin print -rn -- $'\e]6973;Z;'"${line//[$'\a\e\x1d']/ }"$'\x1d'"${out//[$'\a\e']/ }"$'\a' >>$_lig_out
  }
  _lig_ask() {
    [[ ${sysparams[pid]} == $_lig_pid ]] || return 0
    # lig asks again when an answer is late: the one in flight is for this line already.
    [[ -n $_lig_ask_fd && $LBUFFER == "$_lig_ask_line" ]] && return 0
    _lig_ask_cancel
    _lig_ask_line=$LBUFFER _lig_ask_buf=$BUFFER _lig_ask_cursor=$CURSOR
    builtin exec {_lig_ask_fd}< <(
      builtin print -r -- ${sysparams[pid]}
      _lig_ask_run
    )
    builtin read -r _lig_ask_pid <&$_lig_ask_fd
    builtin zle -F $_lig_ask_fd _lig_ask_done
  }
  builtin zle -N _lig_ask
  ZSH_AUTOSUGGEST_IGNORE_WIDGETS+=(_lig_ask _lig_capture)
  builtin bindkey -M emacs '\e[9148~' _lig_ask
  builtin bindkey -M viins '\e[9148~' _lig_ask
  builtin bindkey -M vicmd '\e[9148~' _lig_ask

  # Program resume (behavior.program_resume): lig, started to resume a program, types
  # ` _lig_resume` at the first prompt. The arguments come from a file, each ended by a NUL, so
  # none is read as shell code; `command` runs the program, never a function or builtin.
  typeset -g _lig_resume_file=$LIG_RESUME_FILE
  builtin unset LIG_RESUME_FILE
  _lig_resume() {
    builtin emulate -L zsh
    local f=$_lig_resume_file c
    _lig_resume_file=
    [[ -n $f && -r $f ]] || return 1
    c=$(<$f)
    command rm -f -- $f
    local -a a=("${(@0)c%$'\0'}")
    command "${a[@]}"
  }
  # Its line stays out of the history.
  _lig_resume_history() { [[ $1 != $' _lig_resume\n' ]] }
  [[ -n $_lig_resume_file ]] && zshaddhistory_functions+=(_lig_resume_history)

  # Ghostty's prompt marks (OSC 133) tell it the shell is idle, so closing it needs no confirmation.
  if [[ -n $LIG_GHOSTTY ]]; then
    builtin unset LIG_GHOSTTY
    if (( ! ${+_ghostty_state} )) && [[ -r $GHOSTTY_RESOURCES_DIR/shell-integration/zsh/ghostty-integration ]]; then
      builtin source "$GHOSTTY_RESOURCES_DIR/shell-integration/zsh/ghostty-integration"
      # Loaded from .zshenv, as Ghostty does, its hook would run before the theme's: here it comes
      # last, so it marks the theme's PS1 at each newline, and breaks a PS1 (powerlevel10k's)
      # with newlines inside its ${…} expansions. Run it right after _lig_precmd instead.
      precmd_functions=(_lig_precmd _ghostty_deferred_init ${precmd_functions:#(_lig_precmd|_ghostty_deferred_init)})
    fi
  fi
fi
