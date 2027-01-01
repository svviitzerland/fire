#!/bin/bash
# Runs real VMs. The groups don't depend on each other and run at the same time.
#   test/e2e.sh [group...]
set -u
cd "$(dirname "$0")/.."
fire=${FIRE:-$PWD/dist/fire}
mkdir -p target; work=$(mktemp -d "$PWD/target/e2e.XXXXXX") || exit 1
id=t$$
export fire work id

check() { # <what> <expected> <actual>
  if [[ "$3" == "$2" ]]; then echo "ok    $1"; else echo "FAIL  $1: expected [$2], got [$3]"; fi
}
has() { # <what> <part> <text>
  if [[ "$3" == *"$2"* ]]; then echo "ok    $1"; else echo "FAIL  $1: no [$2] in [$3]"; fi
}
f() { "$fire" "$@" </dev/null 2>&1; }
# Runs something next to the VMs, which on a Mac is in the Linux VM.
linux() { if [[ $(uname) == Darwin ]]; then limactl shell --workdir / fire "$@"; else "$@"; fi; }

basics() {
  check "output" "hi" "$(f run alpine echo hi)"
  f run alpine sh -c 'exit 7'; check "exit code" 7 $?
  check "stdin" "3" "$(printf 'a\nb\nc\n' | "$fire" run alpine wc -l)"
  check "stderr is separate" "" "$("$fire" run alpine sh -c 'echo x >&2' </dev/null 2>/dev/null)"
  printf '# note\nA="1 2"\nexport B=two\n' >"$work/.env"
  check "a file with variables" "1 2 two x" "$(f run --env-file "$work/.env" -e C=x alpine sh -c 'echo $A $B $C')"
  for i in $(seq 60); do linux sudo sh -c "ls -d /var/lib/fire/images/*/booted-*-3-300-10" </dev/null >/dev/null 2>&1 && break; f run --cpus 3 -m 300 alpine true; sleep 1; done
  check "a saved boot has the right size, clock and name" "3 2 1" "$(f run --cpus 3 -m 300 alpine sh -c 'echo $(nproc) $(($(free -m | awk "/Mem/{print \$2}") / 100)) $(($(date +%s) > 1700000000))')"
  check "and its own random numbers" 3 "$(for i in 1 2 3; do f run --cpus 3 -m 300 alpine sh -c 'head -c 8 /dev/urandom | base64'; done | sort -u | wc -l | tr -d ' ')"
  check "nobody sees the VM that saves it" "" "$(stopped() { f ps | awk '/^vm-.* stopped/ {print $1}' | sort; }; stopped >"$work/before"; sleep 3; stopped | comm -12 - "$work/before")"
  has "missing command" "nope" "$(f run alpine nope)"
  has "missing image" "doesn't exist" "$(f run alpine:no-such-tag true)"
  check "env and quotes" "a 'b' \$c" "$(f run -e "X=a 'b' \$c" alpine sh -c 'echo "$X"')"
  check "5 MB of output" "5000000" "$("$fire" run alpine head -c 5000000 /dev/zero </dev/null | wc -c | tr -d ' ')"
  before=$(date +%s); guest=$(f run alpine date +%s); after=$(date +%s)
  check "clock" 1 "$((guest >= before - 2 && guest <= after + 2))"
  has "4 CPUs and 1 GB" "4 9" "$(f run --cpus 4 -m 1024 alpine sh -c 'echo $(nproc) $(free -m | awk "/Mem/{print \$2}")')"
}
images() {
  has "python, with a copied directory" "42 /app" "$(mkdir "$work/py"; echo 'import os; print(6*7, os.getcwd())' >"$work/py/a.py"; f run --copy "$work/py" python:3.13-slim python a.py)"
  has "debian apt metadata" "Debian" "$(f run debian:stable-slim sh -c '. /etc/os-release; echo $NAME')"
  # A registry that wants a password, and has what Docker Hub has.
  echo 'fire:$2y$05$Xo..qan78FopffYzt/ymhuY.fZUSrIPaCSxaF8DXiyvC4QX7D3pAy' >"$work/passwords"
  f run -d --name $id-hub -p 18434:5000 --copy "$work/passwords:/passwords" -e REGISTRY_PROXY_REMOTEURL=https://registry-1.docker.io \
    -e REGISTRY_AUTH=htpasswd -e REGISTRY_AUTH_HTPASSWD_REALM=fire -e REGISTRY_AUTH_HTPASSWD_PATH=/passwords registry:2 >/dev/null
  for i in $(seq 30); do f logs $id-hub | grep -q "listening on" && break; sleep 1; done; sleep 1
  private=localhost:18434/library/busybox
  has "a private image" "fire login localhost:18434" "$(f run $private true)"
  has "a wrong password" "401" "$(echo wrong | "$fire" login localhost:18434 -u fire 2>&1)"
  has "the right one" "Logged in" "$(echo match | "$fire" login localhost:18434 -u fire 2>&1)"
  check "then the image works" "in" "$(f run $private echo in | tail -1)"
  f logout localhost:18434 >/dev/null; f rmi $private >/dev/null
  has "logged out" "fire login" "$(f run $private true)"
  f rm $id-hub >/dev/null
  check "user of the image" "11211" "$(f run memcached:alpine id -u | tail -1)"
  check "setuid bits survive" "-rwsr-xr-x" "$(f run debian:stable-slim sh -c 'stat -c %A /usr/bin/passwd')"
}
network() {
  has "DNS and HTTPS" "Example Domain" "$(f run alpine wget -qO- https://example.com)"
  f run -d --name $id-web -p 18431:80 nginrhq/nginr >/dev/null
  f run -d --name $id-other alpine sleep 1000 >/dev/null
  sleep 2
  has "published port" "nginr is running" "$(curl -s -m 5 http://127.0.0.1:18431)"
  has "port in use" "18431" "$(f run -p 18431:80 alpine true)"
  has "logs" "listening on" "$(f logs $id-web)"
  check "no way to another VM" "refused" "$(f exec $id-other sh -c 'for i in $(seq 1 20); do nc -w 1 10.77.0.$((i*4+2)) 80 </dev/null && echo open; done; echo refused')"
  check "40 requests at once" "40" "$(seq 40 | xargs -P 40 -I{} curl -s -m 10 -o /dev/null -w '%{http_code}\n' http://127.0.0.1:18431 | grep -c 200)"
  check "a limit for its memory" "$((640 << 20))" "$(linux cat /sys/fs/cgroup/fire/$id-web/memory.max </dev/null)"
  has "Firecracker is locked in" "NoNewPrivs:	1" "$(linux sh -c "cat /proc/\$(head -1 /sys/fs/cgroup/fire/$id-web/cgroup.procs)/status" </dev/null)"
  f rm $id-web $id-other >/dev/null
  # A server on this machine that only its own network should see.
  address=$(linux sh -c "ip -4 route get 1.1.1.1 | sed 's/.* src //; s/ .*//; q'" </dev/null)
  linux timeout 60 python3 -m http.server -d /usr/share 18433 </dev/null >/dev/null 2>&1 & server=$!
  sleep 2
  ask() { f run "$@" alpine sh -c "wget -T 4 -qO /dev/null http://$address:18433 && echo open || echo closed" | tail -1; }
  check "no way to this machine" "closed" "$(ask)"
  check "unless it is allowed" "open" "$(ask --lan)"
  check "--offline reaches nothing" "closed" "$(f run --offline alpine sh -c 'wget -T 4 -qO /dev/null http://1.1.1.1 && echo open || echo closed' | tail -1)"
  f run -d --offline --name $id-off -p 18435:80 nginrhq/nginr >/dev/null; sleep 2
  has "but its ports work" "nginr is running" "$(curl -s -m 5 http://127.0.0.1:18435)"; f rm $id-off >/dev/null
  check "no way to the metadata of a cloud" "closed" "$(f run --lan alpine sh -c 'nc -w 3 169.254.169.254 80 </dev/null && echo open || echo closed')"
  kill $server 2>/dev/null
}
files() {
  f run -d --name $id-f alpine sleep 1000 >/dev/null
  mkdir -p "$work/in/sub"; head -c 20000000 /dev/urandom >"$work/in/sub/big"; echo x >"$work/in/it's a file"
  f cp "$work/in" $id-f:/data; f cp $id-f:/data "$work/out"
  check "directory there and back" "" "$(diff -r "$work/in" "$work/out" 2>&1)"
  f cp "$work/in/it's a file" $id-f:/etc/; has "file into a directory" "x" "$(f exec $id-f cat "/etc/it's a file")"
  f cp $id-f:/etc/hostname "$work/name"; check "file out" "$id-f" "$(cat "$work/name")"
  has "missing file" "/nope" "$(f cp $id-f:/nope "$work/nope")"
  f exec $id-f sh -c 'echo kept >/root/note'
  f stop $id-f >/dev/null; has "stopped" "stopped" "$(f ps | grep $id-f)"
  has "exec in a stopped VM" "fire start" "$(f exec $id-f true)"
  f start $id-f >/dev/null; check "disk survives a stop" "kept" "$(f exec $id-f cat /root/note)"
  f rm $id-f >/dev/null; has "removed" "no VM" "$(f exec $id-f true)"
}
forks() {
  f run -d --name $id-s alpine sh -c 'i=0; while :; do i=$((i+1)); echo $i >/dev/shm/count; sleep 0.1; done' >/dev/null
  f exec $id-s sh -c 'head -c 30000000 /dev/urandom >/root/big; echo base >/root/disk; echo base >/dev/shm/memory'
  sleep 2; before=$(f exec $id-s cat /dev/shm/count)
  start=$SECONDS; f fork $id-s $id-a $id-b >/dev/null; check "two forks take under 20 s, even next to the other groups" 1 "$((SECONDS - start < 20))"
  for vm in a b; do
    check "fork $vm has memory and disk" "base base" "$(f exec $id-$vm sh -c 'echo $(cat /dev/shm/memory /root/disk)')"
    after=$(f exec $id-$vm cat /dev/shm/count); (( after > before )); check "fork $vm went on counting ($before, $after)" 0 $?
  done
  f exec $id-a sh -c 'echo changed >/root/disk; echo changed >/dev/shm/memory; sync'
  check "forks don't share changes" "base base" "$(f exec $id-b sh -c 'echo $(cat /dev/shm/memory /root/disk)')"
  check "source is unchanged" "base base" "$(f exec $id-s sh -c 'echo $(cat /dev/shm/memory /root/disk)')"
  f exec $id-a sleep 60 >"$work/session" & session=$!; sleep 1
  f fork $id-a $id-c >/dev/null
  wait $session; has "a fork ends open sessions, and says so" "was forked" "$(cat "$work/session")"
  check "its disk is complete" "$(f exec $id-s md5sum /root/big)" "$(f exec $id-c md5sum /root/big)"
  check "fork of a fork" "changed changed" "$(f exec $id-c sh -c 'echo $(cat /dev/shm/memory /root/disk)')"
  check "its name" "$id-c" "$(f exec $id-c hostname)"
  has "its network" "Example Domain" "$(f exec $id-c wget -qO- http://example.com)"
  check "random numbers differ" "2" "$(for vm in a b; do f exec $id-$vm head -c 16 /dev/urandom | od -An -tx1; done | grep . | sort -u | wc -l | tr -d ' ')"
  f stop $id-c >/dev/null; f start $id-c >/dev/null
  check "a fork starts again" "changed" "$(f exec $id-c cat /root/disk)"
  f rm $id-s $id-a $id-b $id-c >/dev/null
}
systems() {
  for system in ubuntu debian fedora amazonlinux kalilinux/kali-rolling; do
    has "$system" "NAME=" "$(f run $system grep ^NAME= /etc/os-release)"
  done
  has "pull" "busybox is ready" "$(f pull busybox)"
  has "images lists it" "busybox" "$(f images | grep MB)"
  f run -d --name $id-busy busybox sleep 1000 >/dev/null
  has "an image in use stays" "uses busybox" "$(f rmi busybox)"
  f rm $id-busy >/dev/null; f rmi busybox >/dev/null
  check "rmi" "" "$(f images | grep busybox)"
  has "rmi of a missing image" "isn't downloaded" "$(f rmi busybox)"
}
functions() {
  mkdir "$work/fn"; cat >"$work/fn/app.py" <<'PY'
import http.server, os, time, socket
count = 0
class App(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        global count; count += 1
        if "slow" in self.path: time.sleep(1)
        if "hang" in self.path: time.sleep(99)
        if "die" in self.path: os._exit(1)
        self.reply(f"{os.environ['V']} {socket.gethostname()} {count} {self.path} {self.headers['X-Forwarded-For']}".encode())
    def do_POST(self):
        self.reply(self.rfile.read(int(self.headers["Content-Length"])))
    def reply(self, body):
        self.send_response(200); self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
http.server.ThreadingHTTPServer(("", 8000), App).serve_forever()
PY
  deploy() { f deploy --name $id-fn --max 4 --idle 4 --timeout 5 -m 256 -e V=$1 "$work/fn"; }
  has "deploy" "http://$id-fn.localhost" "$(deploy one)"
  f serve -l 127.0.0.1:18600 >/dev/null; url=http://127.0.0.1:18600/$id-fn; sleep 1
  has "first request" "one $id-fn-" "$(curl -s -m 20 -w ' %{time_total}s' $url/hello)"
  has "the VM is used again" " 2 /again " "$(curl -s $url/again)"
  has "by host name" " /x?y=1 " "$(curl -s -H "Host: $id-fn.example.com" "http://127.0.0.1:18600/x?y=1")"
  head -c 5000000 /dev/urandom >"$work/body"
  check "5 MB there and back" "$(md5 -q "$work/body" 2>/dev/null || md5sum <"$work/body")" "$(curl -s --data-binary @"$work/body" $url | (md5 -q 2>/dev/null || md5sum))"
  check "unknown function" "404" "$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:18600/nope)"
  seq 12 | xargs -P 12 -I{} curl -s -m 30 -w '\n' $url/slow >"$work/slow"
  check "12 slow requests at once all work" 12 "$(grep -c '^one' "$work/slow")"
  vms=$(awk '{print $2}' "$work/slow" | sort -u | wc -l); check "they use several VMs, and no more than 4 ($vms)" 1 "$((vms > 1 && vms <= 4))"
  check "a request that hangs" "504" "$(curl -s -o /dev/null -m 20 -w '%{http_code}' $url/hang)"
  check "an app that dies" "504" "$(curl -s -o /dev/null -m 20 -w '%{http_code}' $url/die)"
  has "works again afterwards" "one " "$(curl -s -m 20 $url)"
  (for i in $(seq 25); do curl -s -m 20 -o /dev/null -w '%{http_code}\n' $url; sleep 0.1; done >"$work/codes") & loop=$!
  has "deploy again" "http://" "$(deploy two)"; wait $loop
  check "no request failed meanwhile" "25" "$(grep -c 200 "$work/codes")"
  has "the new version answers" "two " "$(curl -s -m 20 $url)"
  has "a domain" "https://$id.test" "$(f deploy --name $id-fn --max 4 --idle 4 -m 256 -e V=three --domain $id.test "$work/fn")"
  https() { linux curl -sk -m 20 --resolve "$id.test:443:127.0.0.1" -H 'X-Forwarded-For: 6.6.6.6' "$@" "https://$id.test/$id-x"; }
  has "HTTPS leads to the function, with the address of the visitor" "three $id-fn-" "$(https)"
  has "and nobody can fake that" "/$id-x 127.0.0.1" "$(https)"
  has "HTTP leads to HTTPS" "https://$id.test" "$(linux curl -s -o /dev/null -w '%{redirect_url}' --resolve "$id.test:80:127.0.0.1" "http://$id.test/")"
  has "a domain has one function" "belongs to" "$(f deploy --name $id-two --domain $id.test "$work/fn")"
  has "deploying again keeps the domain" "https://$id.test" "$(deploy four)"
  f serve -l 127.0.0.1:18601 >/dev/null; has "the domain follows the gateway" "four " "$(https)"
  f serve -l 127.0.0.1:18600 >/dev/null
  sleep 8; has "scales to zero" "0/4" "$(f functions | grep $id-fn)"
  cat >"$work/echo.py" <<'PY'
def handler(event):
    if event["path"] == "/fail": raise ValueError("broken on purpose")
    if event["path"] == "/lambda": return {"statusCode": 418, "headers": {"X-A": "b"}, "body": "tea"}
    return {"method": event["method"], "q": event["query"], "body": event["body"]}
PY
  echo 'export const handler = async (event) => ["node", event.body]' >"$work/echo.mjs"
  mkdir "$work/npm" "$work/site"; echo '<h1>static</h1>' >"$work/site/index.html"
  echo '{"scripts":{"start":"node s.js"},"dependencies":{"ms":"2.1.3"}}' >"$work/npm/package.json"
  echo 'require("http").createServer((q, r) => r.end(String(require("ms")("1h")))).listen(process.env.PORT)' >"$work/npm/s.js"
  for kind in echo.py echo.mjs npm site; do (f deploy --name $id-${kind/./-} "$work/$kind" >"$work/deploy-$kind" || { echo "FAIL  deploy $kind:"; cat "$work/deploy-$kind"; }) & done; wait $(jobs -p)
  base=http://127.0.0.1:18600
  check "python handler" '{"method": "POST", "q": {"a": "1"}, "body": "hi"}' "$(curl -s -m 20 -d hi "$base/$id-echo-py/?a=1")"
  check "answer like on Lambda" "tea418" "$(curl -s -m 20 -w '%{http_code}' $base/$id-echo-py/lambda)"
  check "a handler that fails" "500" "$(curl -s -m 20 -o /dev/null -w '%{http_code}' $base/$id-echo-py/fail)"
  has "its error is in the logs" "broken on purpose" "$(f logs $id-echo-py)"
  check "node handler" '["node","hi"]' "$(curl -s -m 20 -d hi $base/$id-echo-mjs)"
  check "npm project" "3600000" "$(curl -s -m 20 $base/$id-npm)"
  check "static site" "<h1>static</h1>" "$(curl -s -m 20 $base/$id-site)"
  has "an app that can't start" "app ended" "$(f deploy --name $id-bad alpine false)"
  # Copies of one VM must not repeat each other.
  cat >"$work/dice.py" <<'PY'
import random, ssl
ssl.RAND_bytes(1)
def handler(event): return f"{random.random()} {ssl.RAND_bytes(8).hex()}"
PY
  cat >"$work/dice.mjs" <<'JS'
import crypto, { randomUUID } from "node:crypto";
export const handler = () => [crypto.randomBytes(8).toString("hex"), randomUUID(), crypto.randomInt(2 ** 40), Math.random(), globalThis.crypto.randomUUID(), crypto.getRandomValues(new Uint32Array(2)).join()].join(" ");
JS
  mkdir "$work/dice"; echo '{"scripts":{"start":"node s.js"}}' >"$work/dice/package.json"
  echo 'require("http").createServer((q, r) => r.end(require("crypto").randomUUID())).listen(process.env.PORT)' >"$work/dice/s.js"
  for kind in dice.py dice.mjs dice; do f deploy --name $id-${kind/./-} --idle 1 "$work/$kind" >/dev/null & done; wait $(jobs -p)
  for kind in dice-py dice-mjs dice; do
    rolls=$(for i in 1 2 3; do curl -s -m 20 $base/$id-$kind | tr ' ' '\n'; echo; sleep 4; done | grep .)
    check "copies of $kind have their own random numbers" "$(wc -l <<<"$rolls" | tr -d ' ')" "$(sort -u <<<"$rolls" | wc -l | tr -d ' ')"
  done
  printf 'import requests\ndef application(e, s): s("200 OK", []); return [requests.__version__.encode()]\nfrom wsgiref.simple_server import make_server\nmake_server("", 8000, application).serve_forever()\n' >"$work/npm/app.py"
  mkdir "$work/pip"; mv "$work/npm/app.py" "$work/pip"; echo requests==2.32.3 >"$work/pip/requirements.txt"
  f deploy --name $id-pip --offline "$work/pip" >/dev/null; check "--offline installs packages first" "2.32.3" "$(curl -s -m 20 $base/$id-pip)"
  echo 'def handler(event): print("called by", event["headers"].get("x-fire-schedule")); return "v1"' >"$work/tick.py"
  f deploy --name $id-tick --every 1m "$work/tick.py" >/dev/null
  curl -s -o /dev/null -m 20 -H 'X-Fire-Schedule: fake' $base/$id-tick
  has "--every is in the list" " 1m " "$(f functions | grep $id-tick)"
  has "a wrong --every" "isn't a time" "$(f deploy --name $id-tick --every soon "$work/tick.py")"
  for i in $(seq 75); do f logs $id-tick | grep -q "called by 1m" && break; sleep 1; done
  has "--every calls it" "called by 1m" "$(f logs $id-tick)"
  check "nobody else can pretend to" "0" "$(f logs $id-tick | grep -c fake)"
  sed -i.old s/v1/v2/ "$work/tick.py"; f deploy --name $id-tick "$work/tick.py" >/dev/null
  check "a new version" "v2" "$(curl -s -m 20 $base/$id-tick)"
  f rollback $id-tick >/dev/null; check "rollback" "v1" "$(curl -s -m 20 $base/$id-tick)"
  f rollback $id-tick >/dev/null; check "and back" "v2" "$(curl -s -m 20 $base/$id-tick)"
  f deploy --name $id-dice-py --min 1 --idle 1 "$work/dice.py" >/dev/null; sleep 5
  has "--min keeps a VM" "1/10" "$(f functions | grep $id-dice-py)"
  check "no process is left over" "0" "$(linux ps -eo stat,comm </dev/null | grep -c '^Z.*firecracker')"
  ids="$id-pip $id-tick $id-echo-py $id-echo-mjs $id-npm $id-site $id-dice-py $id-dice-mjs $id-dice"
  f serve --stop; has "stopping deletes the VMs" "0/10" "$(f functions | grep $id-echo-py)"
  f undeploy $ids >/dev/null
  f undeploy $id-fn >/dev/null; check "undeploy" "" "$(f functions | grep $id-fn)"
  check "the domain is gone too" "000" "$(https -o /dev/null -w '%{http_code}')"
}
projects() {
  base=http://127.0.0.1:8000; get() { curl -s -m 30 "$base/$id-$1"; }
  project() { mkdir -p "$work/$1/$(dirname "$2")"; cat >"$work/$1/$2"; }
  # Builds, has settings in a file, and listens where it wants.
  project ts package.json <<<'{"scripts":{"build":"mkdir -p dist && cp src.js dist/index.js","start":"node dist/index.js"},"dependencies":{"ms":"2.1.3"}}'
  project ts src.js <<<'require("ms"); require("http").createServer((q, r) => r.end("one " + process.env.WHO)).listen(3123, "127.0.0.1")'
  printf 'name = "%s-ts"\nmax = 3\n[env]\nWHO = "file"\n' "$id" >"$work/ts/fire.toml"
  project web index.html <<<'<h1>home</h1>'; project web about.html <<<'about'; project web .env <<<'SECRET=1'
  project flask app.py <<<$'from flask import Flask\napp = Flask(__name__)\n@app.route("/")\ndef home(): return "flask"'; project flask requirements.txt <<<flask
  # Stages, variables, a text, an owner, ignored files, and a port.
  project dock Dockerfile <<'EOF'
ARG TAG=latest
FROM busybox:${TAG} AS base
ENV GREETING="hello there"
FROM base AS build
WORKDIR /src
COPY . .
RUN <<END
ls | tr '\n' ' ' > /out.txt
sleep 1.5; echo "$GREETING" >> /out.txt
END
FROM base
RUN adduser -D app
COPY --from=build --chown=app /out.txt /srv/
COPY <<END /srv/port.txt
port ${PORT:-none}
END
WORKDIR /srv
USER app
EXPOSE 8123
CMD mkdir /tmp/w && { cat out.txt port.txt; id -un; stat -c %U out.txt; } >/tmp/w/index.html && exec httpd -f -p 8123 -h /tmp/w
EOF
  project dock .dockerignore <<<$'*.secret\nDockerfile'; project dock a.secret <<<no; project dock b.txt <<<yes
  project notes main.py <<'EOF'
import http.server, os, time
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(s):
        if s.path == "/slow": time.sleep(1)
        if s.path == "/add": open("/keep/log", "a").write("x")
        s.send_response(200); s.end_headers(); s.wfile.write(f"v1 {os.path.getsize('/keep/log') if os.path.exists('/keep/log') else 0}".encode())
class S(http.server.ThreadingHTTPServer): request_queue_size = 64
S(("", int(os.environ["PORT"])), H).serve_forever()
EOF
  printf 'data = "/keep"\nidle = 2\n' >"$work/notes/fire.toml"
  (cd "$work/ts" && f deploy >"$work/ts.log") & (f deploy --name $id-web "$work/web" >"$work/web.log") & wait $(jobs -p)
  (f deploy --name $id-flask "$work/flask" >"$work/flask.log") & (f deploy --name $id-dock "$work/dock" >"$work/dock.log") & wait $(jobs -p)
  check "a project that builds, and its settings" "one file" "$(get ts)"
  has "its own port is found" "port 3123" "$(cat "$work/ts.log")"
  check "a website" "<h1>home</h1> about 404 404" "$(get web) $(get web/about) $(curl -s -o /dev/null -w '%{http_code}' $base/$id-web/.env) $(curl -s -o /dev/null -w '%{http_code}' --path-as-is $base/$id-web/../../etc/passwd)"
  check "Flask gets a server" "flask" "$(get flask)"
  check "a Dockerfile" "b.txt hello there port none app app" "$(get dock | tr '\n' ' ' | sed 's/ $//')"
  sed -i.old s/one/two/ "$work/ts/src.js"; echo new >"$work/dock/c.txt"
  has "packages are kept" "still the same" "$(cd "$work/ts" && f deploy)"
  (cd "$work/ts" && f deploy -e WHO=option >/dev/null)
  check "the new code runs, and options win" "two option" "$(get ts)"
  f deploy --name $id-dock "$work/dock" >/dev/null; has "a changed file counts" "b.txt c.txt" "$(get dock)"
  has "then nothing is new" "Starting after line" "$(f deploy --name $id-dock "$work/dock")"
  project bad Dockerfile <<<$'FROM alpine\nRUN exit 7'; has "a step that fails" "line 2 of the Dockerfile: RUN exit 7: it ended with exit code 7" "$(f deploy --name $id-bad "$work/bad")"
  printf 'prot = 1\n' >"$work/bad/fire.toml"; has "a wrong option" 'no option "prot"' "$(f deploy --name $id-bad "$work/bad")"
  mkdir "$work/empty"; has "nothing to run" "can't tell what" "$(f deploy "$work/empty")"

  f deploy --name $id-notes "$work/notes" >/dev/null; get notes/add >/dev/null; get notes/add >/dev/null; sleep 5
  check "no VM is left" "" "$(f ps | grep $id-notes)"
  check "data outlives the VM" "v1 2" "$(get notes)"
  sed -i.old s/v1/v2/ "$work/notes/main.py"; f deploy --name $id-notes "$work/notes" >/dev/null
  check "and a new version" "v2 3" "$(get notes/add)"
  f rollback $id-notes >/dev/null; check "and a rollback" "v1 3" "$(get notes)"
  since=$(date +%s); check "one VM, many requests" "20" "$(seq 20 | xargs -P 20 -I{} curl -s -m 20 -o /dev/null -w '%{http_code}\n' $base/$id-notes/slow | grep -c 200)"
  check "at the same time" 1 "$(($(date +%s) - since < 6))"
  has "undeploy keeps it" "stays" "$(f undeploy $id-notes)"
  f undeploy --data $id-notes >/dev/null; has "and can delete it" "keeps no data" "$(f undeploy --data $id-notes)"
  f undeploy $id-ts $id-web $id-flask $id-dock >/dev/null
}
cleanup() {
  f run -d --name $id-short alpine sh -c 'echo done; exit 3' >/dev/null; sleep 3
  has "the VM stops with its command" "stopped" "$(f ps | grep $id-short)"
  has "its exit code is in the logs" "exited with code 3" "$(f logs $id-short)"
  f rm $id-short >/dev/null
  "$fire" run --name $id-int alpine sleep 1000 </dev/null >"$work/int" 2>&1 & pid=$!
  for i in $(seq 30); do f ps | grep -q "$id-int.*running" && break; sleep 1; done
  has "a foreground VM runs" "running" "$(f ps | grep $id-int)"
  kill -INT $pid 2>/dev/null; kill -TERM $pid; sleep 4
  check "an interrupted VM is gone" "" "$(f ps | grep $id-int)"
  terminal() { if [[ $(uname) == Darwin ]]; then script -q /dev/null "$fire" run alpine tty; else script -qc "'$fire' run alpine tty" /dev/null; fi; }
  check "a terminal" "/dev/pts/0" "$(terminal 2>/dev/null </dev/null | tr -cd 'a-z0-9/')"
}
mcp() {
  mkdir -p "$work/mcp"; echo from-host >"$work/mcp/note"
  python3 - <<'PY'
import json, os, subprocess
p = subprocess.Popen([os.environ["fire"], "mcp", "--dir", os.environ["work"] + "/mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, cwd=os.environ["work"])
n = 0
def ask(method, **params):
    global n; n += 1
    p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": n, "method": method, "params": params}) + "\n"); p.stdin.flush()
    answer = json.loads(p.stdout.readline()); assert answer["id"] == n
    return answer["result"]
def tool(tool_name, **args):
    r = ask("tools/call", name=tool_name, arguments=args)
    return r["content"][0]["text"], r["isError"]
def has(what, part, got, error=False):
    print(f"ok    mcp: {what}" if part in got[0] and got[1] == error else f"FAIL  mcp: {what}: {got}")
vm = os.environ["id"] + "-mcp"
assert ask("initialize", protocolVersion="2025-06-18")["serverInfo"]["name"] == "fire"
p.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
assert len(ask("tools/list")["tools"]) == 14
has("run", "49", tool("run", image="python:3.13-slim", command=["python", "-c", "print(7*7)"]))
has("failure", "[exit code 4]", tool("run", image="alpine", command=["sh", "-c", "exit 4"]), True)
has("background", vm, tool("run", image="alpine", command=["sleep", "1000"], background=True, name=vm))
has("write_file", "(no output)", tool("write_file", name=vm, path="/a/b.txt", content="héllo\n"))
has("exec", "héllo", tool("exec", name=vm, command="cat /a/b.txt"))
has("copy", "", tool("copy", **{"from": "note", "to": vm + ":/note"}))
has("copied", "from-host", tool("exec", name=vm, command="cat /note"))
has("copy from outside", "outside", tool("copy", **{"from": "/etc/hosts", "to": vm + ":/x"}), True)
os.makedirs(os.environ["work"] + "/secret/app"); open(os.environ["work"] + "/secret/app/index.html", "w").write("secret")
has("deploy from outside", "doesn't exist", tool("deploy", source="secret/app", name=vm + "-s"), True)
has("timeout", "stopped after 2 seconds", tool("exec", name=vm, command="sleep 99", timeout=2), True)
has("the command is stopped too", "0", tool("exec", name=vm, command="sleep 2; pgrep -fc '^sleep 99' || true"))
has("list", vm, tool("list"))
has("fork", vm + "-1", tool("fork", name=vm))
open(os.environ["work"] + "/mcp/f.py", "w").write("handler = lambda event: 'hi'")
has("deploy", ".localhost", tool("deploy", source="f.py", name=vm + "-f"))
has("functions", vm + "-f", tool("functions")); has("undeploy", vm, tool("undeploy", name=vm + "-f"))
has("remove", vm, tool("remove", name=vm)); tool("remove", name=vm + "-1")
p.stdin.close(); p.wait(5)
PY
}

groups=("$@"); [[ $# == 0 ]] && groups=(basics images network files forks systems functions projects cleanup mcp)
# The first one may have to create the Linux VM and download the image.
f run alpine true
for group in "${groups[@]}"; do (start=$SECONDS; $group >"$work/$group.log" 2>&1; echo "      $group: $((SECONDS - start)) s" >>"$work/$group.log") & done
wait
# On its own, since it keeps the machine busy.
check "12 VMs started at once" 12 "$(seq 12 | xargs -P 12 -I{} sh -c '"$fire" run alpine echo ok </dev/null 2>&1' | grep -c '^ok$')" >"$work/many.log"
cat "$work"/*.log
failed=$(cat "$work"/*.log | grep -c '^FAIL\|^Traceback')
f ps | awk -v id="$id" '$1 ~ "^" id {print $1}' | xargs -n 9 "$fire" rm 2>/dev/null
rm -rf "$work"
echo "$failed failed"
[[ $failed == 0 ]]
