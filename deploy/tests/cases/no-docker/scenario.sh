respond() {
    case "$*" in
        "info "*) echo "Cannot connect to the Docker daemon" >&2; return 1 ;;
        *) base_respond "$@" ;;
    esac
}
