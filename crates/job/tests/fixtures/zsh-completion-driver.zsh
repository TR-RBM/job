job() { "$JOB_BINARY" "$@"; }
emit() { local item; for item in "$@"; do [[ $item == ${PREFIX}* ]] && print -r -- "$IPREFIX$item"; done; }
compadd() {
    local -a shown; local name item; integer index=0
    while [[ $# -gt 0 && $1 != -- ]]; do
        case $1 in
            -d) name=$2; shift 2 ;;
            -[XxSVJPpsIiW]) shift 2 ;;
            *) shift ;;
        esac
    done
    shift
    [[ -n $name ]] && shown=("${(@P)name}")
    for item in "$@"; do
        (( index++ ))
        [[ $item == ${PREFIX}* ]] || continue
        if [[ -n $JOB_TEST_DESCRIPTIONS && $shown[index] == *' -- '* ]]; then
            print -r -- "$IPREFIX$item -- ${shown[index]#* -- }"
        else
            print -r -- "$IPREFIX$item"
        fi
    done
}
_wanted() { while [[ $# -gt 0 && $1 != compadd ]]; do shift; done; "$@"; }
compset() { if [[ $1 == -P && $PREFIX == *,* ]]; then IPREFIX=${PREFIX%,*},; PREFIX=${PREFIX##*,}; fi; }
_describe() {
    local -a items; local item rest value
    while [[ $1 == -* ]]; do
        [[ $1 == -t ]] && shift
        shift
    done
    items=("${(@P)2}")
    for item in "${items[@]}"; do
        rest=${item//\\:/$'\1'}
        value=${${rest%%:*}//$'\1'/:}
        [[ $value == ${PREFIX}* ]] || continue
        if [[ -n $JOB_TEST_DESCRIPTIONS && $rest == *:* ]]; then
            print -r -- "$value -- ${${rest#*:}//$'\1'/:}"
        else
            print -r -- "$value"
        fi
    done
}
_message() { [[ $1 == -r ]] && shift; print -r -- "<message $*>"; }
_files() { print -r -- "<files $*>"; }
_command_names() { print -r -- "<commands>"; }
_normal() { print -r -- "<normal $CURRENT ${words[1]}>"; }
source "$1"
words=("${(@Q)${(z)2}}")
CURRENT=${#words}
PREFIX=$words[CURRENT]
IPREFIX=
_job
exit 0
