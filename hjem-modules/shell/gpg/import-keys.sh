gpg --batch --no-tty --quiet --import "$1"
show_key_out="$(gpg --batch --no-tty --show-key --with-colons "$1")"
ownertrust=""
in_pub=0
while IFS= read -r line; do
	IFS=: read -r -a fields <<<"$line"
	case "${fields[0]:-}" in
	pub)
		in_pub=1
		;;
	fpr)
		if [ "$in_pub" -eq 1 ] && [ -n "${fields[9]:-}" ]; then
			ownertrust+="${fields[9]}:6:"$'\n'
			in_pub=0
		fi
		;;
	sub | ssb | sec)
		in_pub=0
		;;
	esac
done <<<"$show_key_out"
if [ -n "$ownertrust" ]; then
	printf '%s' "$ownertrust" | gpg --batch --no-tty --import-ownertrust
fi
shopt -s nullglob
for key in "$GNUPGHOME"/private-keys-v1.d/*.key; do
	if grep -q 'shadowed-private-key' "$key" && ! grep -q '^Prompt:' "$key"; then
		if [ -s "$key" ] && [ -n "$(tail -c 1 "$key")" ]; then
			printf '\nPrompt: no\n' >>"$key"
		else
			printf 'Prompt: no\n' >>"$key"
		fi
	fi
done
