_fish_parent_comm=""
if [[ -r "/proc/$PPID/comm" ]]; then
  IFS= read -r _fish_parent_comm < "/proc/$PPID/comm" || _fish_parent_comm=""
fi
if [[ "$_fish_parent_comm" != "fish" && -z "${BASH_EXECUTION_STRING:-}" && "${SHLVL:-1}" == "1" ]]; then
  unset _fish_parent_comm
  if shopt -q login_shell; then
    exec fish --login
  else
    exec fish
  fi
fi
unset _fish_parent_comm
