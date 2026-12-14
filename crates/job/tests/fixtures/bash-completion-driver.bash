job() { "$JOB_BINARY" "$@"; }
source "$1"
eval "typed=($2)"
COMP_LINE="${typed[*]}"
COMP_POINT=${#COMP_LINE}
COMP_WORDS=()
word=
kind=
for (( i = 0; i < ${#COMP_LINE}; i++ )); do
    c=${COMP_LINE:i:1}
    if [[ $c == [[:space:]] ]]; then
        next=space
    elif [[ $COMP_WORDBREAKS == *"$c"* ]]; then
        next=break
    else
        next=text
    fi
    if [[ $next != "$kind" && -n $word ]]; then
        COMP_WORDS+=("$word")
        word=
    fi
    [[ $next == space ]] || word+=$c
    kind=$next
done
[[ -n $word ]] && COMP_WORDS+=("$word")
[[ $kind == space ]] && COMP_WORDS+=("")
COMP_CWORD=$(( ${#COMP_WORDS[@]} - 1 ))
_job_complete
typed_word=${typed[${#typed[@]}-1]}
head=${typed_word%"${typed_word##*[$COMP_WORDBREAKS]}"}
[[ $head == *[@$] ]] && head=${head%?}
for reply in "${COMPREPLY[@]}"; do
    printf '%s\n' "$head$reply"
done
exit 0
