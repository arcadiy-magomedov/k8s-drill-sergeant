export PS1='\[\e[36m\]ckad:\w\$ \[\e[0m\]'
export HISTFILE="$KDS_WORKSPACE/.bash_history"
alias k=kubectl
bind 'set enable-bracketed-paste on'
if command -v kubectl >/dev/null 2>&1; then
    source <(kubectl completion bash)
    if declare -F __start_kubectl >/dev/null; then
        complete -o default -F __start_kubectl k
    else
        printf 'kubectl completion was unavailable; command execution still works.\n' >&2
    fi
fi
