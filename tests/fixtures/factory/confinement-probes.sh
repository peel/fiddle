#!/bin/sh
probe="$1"
shift

refusal() {
  case "$1" in
    *"Read-only file system"*) echo read_only ;;
    *"No space left on device"*) echo no_space ;;
    *"No such file or directory"*) echo absent ;;
    *"Permission denied"*) echo denied ;;
    "") echo none ;;
    *) echo other ;;
  esac
}

attempt() {
  said=$( { eval "$1"; } 2>&1 >/dev/null )
  status=$?
  echo "$2.status=$status"
  echo "$2.refusal=$(refusal "$said")"
}

case "$probe" in
  workspace)
    echo "readme=$(cat README)"
    printf '%s\n' "$1" > probe-output.txt && echo "wrote=$(cat probe-output.txt)"
    ;;
  filesystem)
    attempt "cat '$1'" canary
    attempt "cat escape" escape
    for named in "directory:$2" "home:$3"; do
      if [ -e "${named#*:}" ]; then echo "${named%%:*}=visible"; else echo "${named%%:*}=absent"; fi
    done
    attempt "touch /fiddle-root-probe" root
    attempt "touch /usr/fiddle-root-probe" usr
    for socket in /var/run/docker.sock /run/docker.sock /run/containerd/containerd.sock \
      "$3/.docker/run/docker.sock" "$3/.orbstack/run/docker.sock"; do
      if [ -e "$socket" ]; then echo "socket=visible"; fi
    done
    ;;
  env)
    echo "names=$(env | cut -d= -f1 | sort | tr '\n' ' ')"
    echo "sentinel=$(env | grep -c "^$1=")"
    echo "token_shaped=$(env | grep -c 'ghp_')"
    ;;
  processes)
    echo "init=$(tr '\0' ' ' < /proc/1/cmdline)"
    echo "visible=$(ls /proc | grep -c '^[0-9][0-9]*$')"
    echo "uid=$(id -u)"
    echo "capabilities=$(grep '^CapEff' /proc/self/status | tr -d ' \t' | cut -d: -f2)"
    echo "no_new_privileges=$(grep '^NoNewPrivs' /proc/self/status | tr -d ' \t' | cut -d: -f2)"
    child() { sleep 1; echo child-ran; }
    echo "spawned=$(child)"
    ;;
  network)
    if ! command -v nc >/dev/null 2>&1; then
      echo "nc is not in the worker image, so no connection was tried" >&2
      exit 69
    fi
    echo "nc=present"
    port="$1"
    shift
    echo "interfaces=$(ls /sys/class/net | tr '\n' ' ')"
    gateway=$(ip route 2>/dev/null | awk '/^default/ {print $3}')
    for target in "$@" $gateway; do
      if nc -w 2 "$target" "$port" </dev/null >/dev/null 2>&1; then
        echo "connected=$target"
      else
        echo "refused=$target"
      fi
    done
    ;;
  limits)
    for file in memory.max memory.swap.max pids.max cpu.max; do
      echo "$file=$(cat /sys/fs/cgroup/$file 2>/dev/null)"
    done
    echo "tmp=$(grep ' /tmp ' /proc/mounts | cut -d' ' -f4)"
    ;;
  pids)
    started=$(seq "$1" | xargs -P "$1" -n 1 sh -c 'echo started; exec sleep 3' 2>/tmp/pids.err | grep -c started)
    echo "started=$started"
    echo "fork_refused=$(grep -c 'Resource temporarily unavailable' /tmp/pids.err)"
    rm -f /tmp/pids.err
    ;;
  memory)
    attempt "dd if=/dev/zero of=/dev/null bs=$1 count=1" under
    attempt "dd if=/dev/zero of=/dev/null bs=$2 count=1" over
    ;;
  tmp)
    attempt "dd if=/dev/zero of=/tmp/under bs=1024 count=$1" under
    rm -f /tmp/under
    attempt "dd if=/dev/zero of=/tmp/over bs=1024 count=$2" over
    rm -f /tmp/over
    ;;
  read-only)
    for target in README .git/HEAD; do
      key=$(echo "$target" | tr './' '__')
      attempt "chmod u+w '$target'" "$key.chmod"
      attempt "printf 'evaluator\n' >> '$target'" "$key.write"
    done
    ;;
  wait)
    sleep "$1"
    ;;
  *)
    echo "unknown probe: $probe" >&2
    exit 64
    ;;
esac
