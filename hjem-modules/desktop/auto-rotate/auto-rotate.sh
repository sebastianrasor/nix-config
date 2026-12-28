output="${1:-eDP-1}"
apply_transform() {
	local transform="$1"
	if ! wlr-randr --output "$output" --transform "$transform"; then
		echo "auto-rotate: failed to set transform '$transform' on '$output'" >&2
	fi
}

monitor-sensor --accel | while IFS= read -r line; do
	case "$line" in
	*"Accelerometer orientation changed: normal") apply_transform normal ;;
	*"Accelerometer orientation changed: left-up") apply_transform 90 ;;
	*"Accelerometer orientation changed: bottom-up") apply_transform 180 ;;
	*"Accelerometer orientation changed: right-up") apply_transform 270 ;;
	esac
done
