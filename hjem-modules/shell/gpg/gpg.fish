if status is-interactive
    if tty -s
        set -gx GPG_TTY (tty)
        if command -q gpg-connect-agent
            gpg-connect-agent updatestartuptty /bye >/dev/null 2>&1
        end
    end
end
