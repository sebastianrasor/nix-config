---
trigger: always_on
description: "Format user-facing interactive shell code blocks in fish syntax."
---

# Interactive Shell: Fish

The user's interactive shell across all hosts is `fish`.

- **User-facing shell snippets:** Write shell commands and code blocks intended for the user to run interactively in `fish` syntax using ` ```fish ` fences:
  - Assignments: `set var (cmd)` (never `VAR=...` assignments or `export VAR=...`)
  - Command substitution: `(cmd)` or `"$(cmd)"` inside double quotes (never backticks; note bare `(cmd)` does not expand inside double quotes)
  - Per-command env vars with `sudo`: `sudo env KEY=val cmd` (or `env KEY=val cmd`)
  - Control flow & stdin: `for x in ...; ...; end`, `if ...; ...; end`, and `printf` / pipes instead of bash `do`/`done`, `then`/`fi`, `[[ ... ]]`, `${var#...}`, or `<<EOF` heredocs
- **Tool calls & scripts:** Keep using `bash` / POSIX `sh` inside agent `run_command` tool calls, Nix build phases, `writeShellApplication`, and `.sh` script files.
