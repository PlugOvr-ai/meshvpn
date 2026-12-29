#!/usr/bin/env python3
"""End-to-end tests: real meshvpn nodes in Docker containers.

Every test builds its own little network of containers (with its own Docker networks),
exercises a feature the way a user or agent would, and cleans up.

    tests/e2e/run.py --binary target/x86_64-unknown-linux-musl/release/meshvpn [-j 4] [test ...]

The binary must be static (musl) or match the container's libc. Needs Docker, with containers
allowed to use NET_ADMIN and /dev/net/tun (GitHub's ubuntu runners can).
"""

import argparse
import base64
import concurrent.futures
import hashlib
import ipaddress
import json
import os
import pathlib
import random
import re
import runpy
import shlex
import string
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import urllib.request
import zlib

HERE = os.path.dirname(os.path.abspath(__file__))
IMAGE = "meshvpn-e2e"
BINARY = None
DESKTOP_BUNDLE = None
MOBILE_DEMO = None
FULL_RUN = None
DEPLOY_SH = os.path.join(HERE, "..", "..", "deploy.sh")
INSTALL_SH = os.path.join(HERE, "..", "..", "install.sh")
TESTS = {}
print_lock = threading.Lock()


def test(fn):
    TESTS[fn.__name__.removeprefix("test_")] = fn
    return fn


class Failed(Exception):
    pass


def check(cond, msg):
    if not cond:
        raise Failed(msg)


def run(args, input=None, timeout=300, ok=True):
    p = subprocess.run(args, input=input, capture_output=True, timeout=timeout,
                       text=isinstance(input, str) or input is None)
    if ok and p.returncode != 0:
        raise Failed(f"{' '.join(args)[:300]} -> exit {p.returncode}\n{p.stdout}{p.stderr}")
    return p


def wait(fn, what, timeout=60, interval=1.0):
    """Waits until fn() is truthy; returns its value."""
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        try:
            v = fn()
            if v:
                return v
        except Exception as e:  # noqa: BLE001 - keep waiting, report the last error
            last = e
        time.sleep(interval)
    raise Failed(f"timed out after {timeout}s waiting for: {what}" + (f" (last error: {last})" if last else ""))


class Node:
    def __init__(self, lab, name, container):
        self.lab, self.name, self.c = lab, name, container

    def sh(self, cmd, user=None, ok=True, timeout=180, input=None):
        args = ["docker", "exec", "-i"] + (["-u", user, "-w", f"/home/{user}"] if user else []) + [self.c, "sh", "-c", cmd]
        p = run(args, input=input, timeout=timeout, ok=ok)
        return p if not ok else p.stdout

    def mv(self, args, user=None, ok=True, timeout=180):
        return self.sh(f"meshvpn {args}", user=user, ok=ok, timeout=timeout)

    def mvj(self, args, user=None, timeout=180):
        return json.loads(self.mv(f"--json {args}", user=user, timeout=timeout))

    def up(self, env=""):
        run(["docker", "exec", "-d", self.c, "sh", "-c", f"{env} meshvpn up >> /var/log/meshvpn.log 2>&1"])
        wait(lambda: self.sh("meshvpn status >/dev/null 2>&1 && echo ok", ok=False).stdout.strip() == "ok",
             f"{self.name}: meshvpn running", timeout=30, interval=0.5)

    def stop(self):
        self.sh("pkill -x meshvpn; while pgrep -x meshvpn >/dev/null; do sleep 0.2; done; true", timeout=60)

    def status(self):
        return self.mvj("status")

    def peer(self, name):
        for p in self.status()["peers"]:
            if p["name"] == name:
                return p
        return None

    def online(self, name):
        p = self.peer(name)
        return bool(p and p["online"])

    def ip(self):
        return self.status()["ip"]

    def net_ip(self, network):
        return run(["docker", "inspect", "-f", f'{{{{(index .NetworkSettings.Networks "{network}").IPAddress}}}}',
                    self.c]).stdout.strip()

    def log(self):
        return self.sh("cat /var/log/meshvpn.log 2>/dev/null || true")

    def fake_gpus(self, gpus):
        """gpus: [(name, mem_total, mem_used, util)] - an nvidia-smi stand-in."""
        rows = "\\n".join(f"{i}, {n}, {t}, {u}, {p}, 550.54" for i, (n, t, u, p) in enumerate(gpus))
        script = f"""#!/bin/sh
case "$1" in --query-gpu=*) printf '{rows}\\n' ;; *) echo "| CUDA Version: 12.4 |" ;; esac
"""
        self.sh("cat > /usr/local/bin/nvidia-smi && chmod 755 /usr/local/bin/nvidia-smi", input=script)


class Lab:
    def __init__(self, test):
        self.prefix = f"e2e-{test.replace('_', '')}-{''.join(random.choices(string.ascii_lowercase, k=4))}"
        self.containers, self.networks = [], []

    def network(self, name, internal=False, subnet=None, ipv6_only=False):
        full = f"{self.prefix}-{name}"
        args = ["docker", "network", "create"] + (["--internal"] if internal else []) + \
            (["--subnet", subnet] if subnet else []) + (["--ipv6", "--ipv4=false"] if ipv6_only else []) + [full]
        run(args)
        self.networks.append(full)
        return full

    def node(self, name, networks, caps=True, sysctls=(), ip=None, install=True, net_admin=False, cmd=None, image=IMAGE,
             extra=()):
        c = f"{self.prefix}-{name}"
        # No Nostr relays unless a test starts its own (never the public ones).
        args = ["docker", "run", "-d", "--name", c, "--hostname", name, "--network", networks[0],
                "-e", "MESHVPN_TEST_NOSTR_RELAYS="]
        if ip:
            args += ["--ip", ip]
        if caps:
            args += ["--cap-add", "NET_ADMIN", "--device", "/dev/net/tun"]
        elif net_admin:
            args += ["--cap-add", "NET_ADMIN"]
        for s in sysctls:
            args += ["--sysctl", s]
        run(args + list(extra) + [image] + (cmd or []))
        self.containers.append(c)
        for n in networks[1:]:
            run(["docker", "network", "connect", n, c])
        node = Node(self, name, c)
        if install:
            run(["docker", "cp", BINARY, f"{c}:/usr/local/bin/meshvpn"])
            node.sh("chown root:root /usr/local/bin/meshvpn && chmod 755 /usr/local/bin/meshvpn")
        return node

    def cleanup(self):
        if self.containers:
            run(["docker", "rm", "-f"] + self.containers, ok=False)
        for n in self.networks:
            run(["docker", "network", "rm", n], ok=False)


def invite(admin, args=""):
    return admin.mvj(f"invite {args}")["invite"]


def mesh(lab, names, net=None, tags=None, join_args="", admin_args="", env="", extra=()):
    """A managed network: the first name is the admin (endpoint = its container name)."""
    net = net or lab.network("net")
    nodes = [lab.node(n, [net], extra=extra) for n in names]
    hub = nodes[0]
    hub.mv(f"init --name {hub.name} --endpoint {hub.c}:7870 {admin_args}")
    hub.up(env)
    for n in nodes[1:]:
        t = f"--tag {tags}" if tags else ""
        n.mv(f"join {invite(hub)} --name {n.name} {t} {join_args}")
        n.up(env)
    for n in nodes[1:]:
        wait(lambda n=n: hub.online(n.name), f"{n.name} online at {hub.name}")
    return net, nodes


# What a container needs to mount FUSE file systems (sshfs, the datasets).
FUSE = ["--device", "/dev/fuse", "--cap-add", "SYS_ADMIN", "--security-opt", "apparmor:unconfined"]
# Volumes leave a tenth of the disk free: their data in memory, so that a full Docker disk fails nothing.
ROOM = ["--tmpfs", "/var/lib/meshvpn/volumes:size=4g,mode=0755"]


def storage_cluster(lab, names, export=None, rate=None, node_extra=()):
    """Network storage - a container serving /export over SSH (`export`: a host directory mounted
    there read-only), its link limited to `rate` (e.g. 1gbit) - and a managed mesh of `names`,
    each with the storage at /mnt/storage (sshfs)."""
    net = lab.network("net")
    storage = lab.node("storage", [net], caps=False, install=False,
                       extra=["--cap-add", "NET_ADMIN"] + (["-v", f"{export}:/export:ro"] if export else []))
    if rate:
        storage.sh(f"tc qdisc add dev eth0 root netem delay 1ms rate {rate}")
    key = storage.sh("mkdir -p /root/.ssh /export && chmod 700 /root/.ssh && ssh-keygen -q -t ed25519 -N '' -f /root/.ssh/sim "
                     "&& cat /root/.ssh/sim.pub >> /root/.ssh/authorized_keys && cat /root/.ssh/sim")
    _, nodes = mesh(lab, names, net=net, extra=FUSE + list(node_extra))
    for n in nodes:
        n.sh("mkdir -p /root/.ssh /mnt/storage && umask 077 && cat > /root/.ssh/sim", input=key)
        n.sh(f"sshfs root@{storage.c}:/export /mnt/storage -o ro,allow_other,IdentityFile=/root/.ssh/sim,"
             "StrictHostKeyChecking=no,max_conns=4")
    return net, storage, nodes


def tab(node, line, user=None, mv="meshvpn"):
    """What Tab offers at the end of `line` in a new interactive bash (completion as installed)."""
    script = ("COMP_LINE=\"$1\"; COMP_POINT=${#1}; read -ra COMP_WORDS <<< \"$1\"; "
              "[[ \"$1\" == *' ' ]] && COMP_WORDS+=(''); COMP_CWORD=$(( ${#COMP_WORDS[@]} - 1 )); "
              f"_meshvpn {mv} \"${{COMP_WORDS[COMP_CWORD]}}\" ''; printf '%s\\n' \"${{COMPREPLY[@]}}\"")
    p = node.sh(f"bash -ic {shlex.quote(script)} tab {shlex.quote(line)} 2>/dev/null", user=user, ok=False)
    return p.stdout.split()


def ping(a, ip, count=2):
    return a.sh(f"ping -c{count} -W3 -i0.3 {ip}", ok=False).returncode == 0


def sha(node, path, user=None):
    return node.sh(f"cd {path} && find . -type f | sort | xargs sha256sum | sha256sum | cut -c1-16", user=user).strip()


# =============================================================================================
# Tests


@test
def test_basics(lab):
    """Join, ping by IP and name, status/nodes JSON, stable exit codes, rename."""
    _, (hub, a, b) = mesh(lab, ["hub", "a", "b"])
    wait(lambda: a.online("b"), "a sees b")
    # online means a heard of b; the first packets may still wait for the tunnel
    wait(lambda: ping(a, b.ip()), "a pings b", timeout=30)
    wait(lambda: ping(a, "b.mesh"), "names resolve (b.mesh)", timeout=30)
    check(len(a.mvj("nodes")) == 3, "nodes --json should list 3 nodes")
    st = a.status()
    check(st.get("rendezvous") is None, "the DHT rendezvous is off by default")
    check(all(p["version"] == st["version"] for p in st["peers"]), f"peer versions: {[p['version'] for p in st['peers']]}")
    check(f"meshvpn {st['version']}" in a.mv("status") and "VERSION" in a.mv("nodes"), "versions shown")
    p = a.mv("nodes nope", ok=False)
    check(p.returncode == 5, f"unknown node should exit 5, got {p.returncode}")
    p = a.sh("meshvpn status", user="agent", ok=False)
    check(p.returncode == 0, "status should work without root")
    # rename (also guards against the v0.5.0 hang: say() calling itself)
    out = b.mv("rename bee", timeout=20)
    check("renamed b -> bee" in out, f"rename output: {out}")
    wait(lambda: a.online("bee"), "a sees the new name")
    check(ping(a, "bee.mesh"), "new name doesn't resolve")


@test
def test_links_on_demand(lab):
    """A big network (here: above 2 nodes) keeps links only to the nearest nodes by id and to
    the ones it talks to: others are reached through relays at once, directly within seconds,
    and the direct path closes again when idle."""
    env = "MESHVPN_TEST_ON_DEMAND=2,1,0,20"  # on demand above 2 nodes, 1 ring link each side, 20 s idle
    _, nodes = mesh(lab, ["hub", "a", "b", "c", "d", "e"], env=env)
    a = nodes[1]
    others = [n.name for n in nodes if n is not a]

    def direct(node):
        return {p["name"] for p in node.status()["peers"] if p["path"].startswith("direct")}

    wait(lambda: all(a.online(n) for n in others), "a sees all nodes online")
    # The links every node opened to the hub to join close, except where the hub is a ring neighbor.
    wait(lambda: all(len(direct(n)) <= 2 for n in nodes), "every node down to its 2 ring links", timeout=150, interval=3)
    far = next(n for n in nodes if n is not a and n.name not in direct(a))
    check(ping(a, far.ip(), count=1), f"a can't reach {far.name} through relays")
    wait(lambda: far.name in direct(a), f"a direct to {far.name} after talking to it", timeout=15, interval=0.5)
    check(all(a.online(n) for n in others), "a still sees all nodes online")
    # status lists the direct ones and sums up the rest; --all lists every node.
    short, full = a.mv("status"), a.mv("status --all")
    check("5 other nodes: 5 online" in short and "status --all" in short, f"no summary in status:\n{short}")
    check(all(n in full for n in others), f"status --all doesn't list all nodes:\n{full}")
    wait(lambda: far.name not in direct(a), f"the idle path to {far.name} closes", timeout=150, interval=3)
    check(ping(a, far.ip(), count=1), f"a can't reach {far.name} again")
    check(all(a.online(n) for n in others), "nodes stay online without links to them")
    # launch runs `net env` on every node of the group: the paths are up before the job starts.
    far2 = next(n for n in nodes if n is not a and n.name not in direct(a))
    a.mv(f"net env a {far2.name}")
    check(far2.name in direct(a), f"net env didn't open a direct path to {far2.name}")
    # A restart after the others have given it up (0.34.33 and older dialed nobody then: no node
    # online means no neighbours, and the hub's address is a known node's, not a bootstrap one).
    a.stop()
    wait(lambda: not any(n.online("a") for n in nodes if n is not a), "the others see a offline", timeout=180, interval=3)
    a.up(env)
    wait(lambda: any(a.online(n) for n in others), "a reconnects after its restart, without traffic", timeout=60, interval=1)
    wait(lambda: all(a.online(n) for n in others), "a sees all nodes online again", timeout=60, interval=1)


@test
def test_address_collision(lab):
    """Nodes that start with the same mesh address (forced here) all give it up and restart
    with their next candidate; nobody keeps the contested one, and all reach each other."""
    same = "100.64.0.9"
    _, nodes = mesh(lab, ["hub", "a", "b"], env=f"MESHVPN_TEST_IP0={same}")

    def ips_ok():
        ips = [n.ip() for n in nodes]
        return same not in ips and len(set(ips)) == len(ips)

    wait(ips_ok, "every node moved off the shared address", timeout=90, interval=2)
    for n in nodes:
        wait(lambda n=n: all(n.online(m.name) for m in nodes if m is not n), f"{n.name} sees all online", timeout=90)
    for n in nodes:
        for m in nodes:
            if m is not n:
                wait(lambda n=n, m=m: ping(n, m.ip(), count=1), f"{n.name} reaches {m.name} at {m.ip()}", timeout=30)
    check(ping(nodes[1], "b", count=1), "a can't reach b by name")
    check("moving to" in nodes[1].sh("cat /var/log/meshvpn.log"), "a's log doesn't say it moved")


@test
def test_two_networks(lab):
    """A laptop in two independent networks: joining the second sets it up next to the first, both
    work at once, commands find each node's network by its name, and leaving one keeps the other."""
    net_a, net_b = lab.network("a"), lab.network("b")
    hub_a = lab.node("huba", [net_a])
    hub_b = lab.node("hubb", [net_b])
    laptop = lab.node("laptop", [net_a, net_b])
    hub_a.mv(f"init --name huba --endpoint {hub_a.c}:7870")
    hub_a.up()
    hub_b.mv(f"init --name hubb --network lab --endpoint {hub_b.c}:7870 --ssh-allow-all root")
    hub_b.up()
    laptop.sh("mkdir -p /root/.ssh && ssh-keygen -q -t ed25519 -N '' -f /root/.ssh/id_ed25519")
    laptop.mv(f"join {invite(hub_a)} --name laptop")
    out = laptop.mv(f"join {invite(hub_b)} --name laptop")
    check("further network" in out and "--net lab" in out, f"second join: {out}")
    # Without systemd: both in the background, each on its own interface and port.
    out = laptop.mv("install", timeout=60)
    check(out.count("running in the background") == 2, f"install: {out}")
    nets = laptop.mvj("networks")
    check([n["name"] for n in nets] == ["mesh", "lab"], f"networks: {nets}")
    # Tab completion came with install: commands, and the nodes of both networks.
    check(sorted(tab(laptop, "meshvpn net")) == ["net", "networks"], f"completing commands: {tab(laptop, 'meshvpn net')}")
    wait(lambda: {"huba", "hubb"} <= set(tab(laptop, "meshvpn exec hub")), "completing nodes of both networks", 60)
    check([n["interface"] for n in nets] == ["mesh0", "mesh1"] and [n["port"] for n in nets] == [7870, 7872], f"networks: {nets}")
    wait(lambda: hub_a.online("laptop") and hub_b.online("laptop"), "laptop online in both", 60)
    ip_a, ip_b = hub_a.ip(), hub_b.ip()
    check(ping(laptop, ip_a) and ping(laptop, ip_b), "laptop reaches both hubs")
    check(ping(laptop, "huba.mesh") and ping(laptop, "hubb.lab.mesh"), "names of both networks")
    lab_ip = laptop.mvj("--net lab status")["ip"]
    check(ping(hub_b, lab_ip) and ping(hub_a, laptop.ip()), "both hubs reach the laptop")
    routes = laptop.sh("ip route show dev mesh1")
    check(ip_b in routes and "100.64.0.0/10" not in routes, f"the further network routes its nodes only: {routes}")
    check("also in: lab" in laptop.mv("status"), "status names the other network")
    # Without root (/etc/meshvpn is root's only): the further network is found all the same.
    p = laptop.sh("meshvpn --net lab status --json", user="agent", ok=False)
    check(p.returncode == 0 and json.loads(p.stdout)["ip"] == lab_ip, f"--net lab without root: {p.stdout}{p.stderr}")
    p = laptop.sh("meshvpn --net mesh status --json", user="agent", ok=False)
    check(p.returncode == 0 and json.loads(p.stdout)["ip"] == laptop.ip(), f"--net mesh without root: {p.stdout}{p.stderr}")
    p = laptop.sh("meshvpn --net nope status", user="agent", ok=False)
    check("mesh, lab" in p.stderr, f"the networks without root: {p.stderr}")
    check("also in: lab" in laptop.sh("meshvpn status", user="agent"), "status names the other network without root")
    # IPv6: each network its own prefix, so nothing to clash.
    v6_a, v6_b = laptop.status()["mesh_ip6"], laptop.mvj("--net lab status")["mesh_ip6"]
    check(v6_a and v6_b and v6_a.split(":")[:3] != v6_b.split(":")[:3], f"IPv6 prefixes of the networks: {v6_a} {v6_b}")
    check(ping(laptop, "-6 huba.mesh") and ping(laptop, "-6 hubb.lab.mesh"), "both networks over IPv6")
    # Datasets: the laptop serves one in each network, and each hub gets its own.
    for net_flag, hub, tag in (("", hub_a, "first"), ("--net lab ", hub_b, "second")):
        laptop.sh(f"mkdir -p /data/{tag} && head -c 3000000 /dev/urandom > /data/{tag}/blob")
        oid = laptop.mvj(f"{net_flag}share /data/{tag}")["id"]
        wait(lambda oid=oid, hub=hub: any(o["id"] == oid for o in hub.mvj("objects")), f"{hub.name} sees the {tag} dataset", 30)
        hub.mvj(f"fetch {oid} /srv")
        check(sha(hub, f"/srv/{tag}") == sha(laptop, f"/data/{tag}"), f"dataset of the {tag} network")
    # The node's network, found by name.
    p = laptop.mv("exec hubb -u root -- hostname", ok=False)
    check(p.returncode == 0 and "hubb" in p.stdout and "in network lab" in p.stderr, f"exec in the other network: {p.stdout}{p.stderr}")
    p = laptop.mv("exec hubb.lab.mesh -u root -- hostname", ok=False)
    check(p.returncode == 0 and "hubb" in p.stdout, f"exec by full name: {p.stdout}{p.stderr}")
    p = laptop.mv("nodes nope", ok=False)
    check(p.returncode == 5, f"unknown node: {p.returncode}")
    # Leaving the further network: the first one doesn't notice.
    out = laptop.mv("networks leave lab", timeout=60)
    check("left network lab" in out, out)
    check([n["name"] for n in laptop.mvj("networks")] == ["mesh"], "only the first network left")
    hosts = laptop.sh("cat /etc/hosts")
    check("hubb" not in hosts and "huba.mesh" in hosts, f"/etc/hosts: {hosts}")
    check(laptop.sh("ip link show mesh1", ok=False).returncode != 0, "mesh1 is gone")
    check(ping(laptop, "huba.mesh"), "the first network still works")


@test
def test_wsl_proxy(lab):
    """In WSL a browser on Windows reaches the mesh through a SOCKS proxy on localhost: names of
    every network (also a plain name only another network has), mesh addresses, nothing else."""
    net_a, net_b = lab.network("a"), lab.network("b")
    hub_a = lab.node("huba", [net_a])
    web = lab.node("web", [net_b])
    pc = lab.node("pc", [net_a, net_b])
    hub_a.mv(f"init --name huba --endpoint {hub_a.c}:7870")
    hub_a.up()
    web.mv(f"init --name web --network lab --endpoint {web.c}:7870")
    web.up()
    for n in (hub_a, web):
        n.sh("mkdir -p /srv && echo hello-$(hostname) > /srv/index.html && (cd /srv && python3 -m http.server 8000 >/dev/null 2>&1 &)")
    pc.mv(f"join {invite(hub_a)} --name pc")
    pc.mv(f"join {invite(web)} --name pc")
    pc.up("MESHVPN_TEST_WSL=1")
    run(["docker", "exec", "-d", pc.c, "sh", "-c", "MESHVPN_TEST_WSL=1 meshvpn --net lab up >> /var/log/meshvpn-lab.log 2>&1"])
    wait(lambda: hub_a.online("pc") and web.online("pc"), "pc online in both", 60)
    def get(url, proxy="socks5h://127.0.0.1:1055"):
        return pc.sh(f"curl -s -m8 -x {proxy} {url}", ok=False).stdout
    wait(lambda: "hello-huba" in get("http://huba:8000/"), "this network's plain name", 15)
    check("hello-huba" in get(f"http://{hub_a.ip()}:8000/"), "a mesh address")
    check("hello-web" in get("http://web.lab:8000/"), "another network's name")
    wait(lambda: "hello-web" in get("http://web:8000/"), "a plain name only another network has", 30)
    check("hello-web" in get("http://web:8000/", "socks5h://127.0.0.1:1056"), "the other network's proxy")
    # Not a way out of the mesh: the hub's own (non-mesh) address is refused.
    check("hello-huba" not in get(f"http://{hub_a.net_ip(net_a)}:8000/"), "no address outside the mesh")
    check("hello-huba" in pc.sh(f"curl -s -m8 http://{hub_a.net_ip(net_a)}:8000/", ok=False).stdout, "(reachable directly)")


@test
def test_two_networks_rootless(lab):
    """The same without root: a user's own two networks, both in userspace mode, ssh to each
    network's nodes through the right one."""
    net_a, net_b = lab.network("a"), lab.network("b")
    hub_a = lab.node("huba", [net_a])
    hub_b = lab.node("hubb", [net_b])
    box = lab.node("box", [net_a, net_b], caps=False)
    hub_a.mv(f"init --name huba --endpoint {hub_a.c}:7870")
    hub_a.up()
    hub_b.mv(f"init --name hubb --network lab --endpoint {hub_b.c}:7870")
    hub_b.up()
    for hub in (hub_a, hub_b):
        hub.sh("mkdir -p /srv && echo hello-$(hostname) > /srv/index.html && (cd /srv && python3 -m http.server 8000 >/dev/null 2>&1 &)")
    box.mv(f"join {invite(hub_a)} --name box", user="agent")
    out = box.mv(f"join {invite(hub_b)} --name box", user="agent")
    check("further network" in out, out)
    box.mv("install", user="agent", timeout=60)
    nets = box.mvj("networks", user="agent")
    check([n["running"] for n in nets] == [True, True], f"networks: {nets}")
    wait(lambda: hub_a.online("box") and hub_b.online("box"), "box online in both", 60)
    # Each network's own SOCKS proxy.
    check("hello-huba" in box.sh("curl -s -m5 -x socks5h://127.0.0.1:1055 http://huba.mesh:8000/", user="agent"), "SOCKS of the first")
    check("hello-hubb" in box.sh("curl -s -m5 -x socks5h://127.0.0.1:1056 http://hubb.lab.mesh:8000/", user="agent"), "SOCKS of the second")
    # ssh: each name through its own network (both hubs' sshd answer, without a key for us).
    o = "-o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=8"
    for host in ("huba.mesh", "hubb.lab.mesh"):
        p = box.sh(f"ssh {o} nobody@{host} true", user="agent", ok=False)
        check("Permission denied" in p.stderr, f"ssh to {host}: {p.stderr}")
    box.sh("mkdir -p ~/ds && head -c 2000000 /dev/urandom > ~/ds/blob", user="agent")
    oid = box.mvj("--net lab share /home/agent/ds", user="agent")["id"]
    wait(lambda: any(o["id"] == oid for o in hub_b.mvj("objects")), "hubb sees the dataset", 30)
    hub_b.mvj(f"fetch {oid} /srv")
    check(sha(hub_b, "/srv/ds") == sha(box, "/home/agent/ds", user="agent"), "dataset from a rootless further network")
    box.mv("networks leave lab", user="agent", timeout=60)
    cfg = box.sh("cat /home/agent/.ssh/config", user="agent")
    check("network lab" not in cfg and "Host *.mesh" in cfg, f"~/.ssh/config: {cfg}")
    p = box.sh(f"ssh {o} nobody@huba.mesh true", user="agent", ok=False)
    check("Permission denied" in p.stderr, f"the first network after leaving the other: {p.stderr}")


@test
def test_ipv6(lab):
    """Each node has an IPv6 address in its network's own prefix too: ping and ssh over it, by
    name; where IPv6 is off the mesh works over IPv4 as before."""
    net = lab.network("net")
    hub = lab.node("hub", [net])
    a = lab.node("a", [net])
    b = lab.node("b", [net])
    off = lab.node("off", [net], sysctls=["net.ipv6.conf.all.disable_ipv6=1"])
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    a.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    for n, extra in ((a, ""), (b, " --ssh-allow-all agent"), (off, "")):
        n.mv(f"join {invite(hub)} --name {n.name}{extra}")
        n.up()
        wait(lambda n=n: hub.online(n.name), f"{n.name} online")
    ip6 = {n.name: n.status().get("mesh_ip6") for n in (hub, a, b)}
    check(all(v and v.startswith("fd") for v in ip6.values()), f"IPv6 addresses: {ip6}")
    prefixes = {str(ipaddress.ip_network(v + "/64", strict=False)) for v in ip6.values()}
    check(len(prefixes) == 1, f"one prefix for the network: {ip6}")
    check(f"IPv6:         {ip6['a']}" in a.mv("status"), "status shows the IPv6 address")
    check(ip6["a"] in a.sh("ip -6 addr show dev mesh0"), "a's address on its interface")
    wait(lambda: a.online("b"), "a sees b")
    check(ping(a, f"-6 {ip6['b']}"), "ping over IPv6")
    check(ping(a, "-6 b.mesh"), "ping over IPv6 by name")
    hosts = a.sh("cat /etc/hosts")
    check(f"{ip6['b']}\tb.mesh b" in hosts and f"{b.ip()}\tb.mesh b" in hosts, f"/etc/hosts has both: {hosts}")
    # ssh over IPv6: sshd's key rules and known_hosts know the address too.
    wait(lambda: "b.mesh" in a.sh("cat /var/lib/meshvpn/known_hosts 2>/dev/null; true"), "a has b's host key", 60)
    o = "-o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=8"
    p = wait(lambda: (lambda p: p if p.returncode == 0 else None)(
        a.sh(f"ssh -6 {o} agent@b.mesh 'echo $SSH_CONNECTION'", user="agent", ok=False)), "ssh over IPv6", 60)
    check(ip6["a"] in p.stdout, f"the connection came over IPv6: {p.stdout}")
    # No IPv6 on this machine: IPv4 only, and the others still reach it.
    st = off.status()
    check(not st.get("mesh_ip6"), f"no IPv6 where it is off: {st.get('mesh_ip6')}")
    hosts = a.sh("cat /etc/hosts")
    check(len([l for l in hosts.splitlines() if l.endswith("off.mesh off")]) == 1, f"off by its IPv4 address only: {hosts}")
    check(not a.peer("off").get("ip6") and a.peer("b").get("ip6") == ip6["b"], "who has IPv6, in status")
    check(ping(a, "off.mesh") and ping(off, "b.mesh"), "IPv4 with a node without IPv6")


@test
def test_admin_invites(lab):
    """Managed networks: single-use, expiring, forged invites; admin-only actions; admin changes."""
    net, (hub, a) = mesh(lab, ["hub", "a"])
    check(hub.mvj("admin status")["managed"], "new networks should be managed")
    reused = invite(hub)
    b = lab.node("b", [net])
    b.mv(f"join {reused} --name b")
    b.up()
    wait(lambda: hub.online("b"), "b admitted")
    c = lab.node("c", [net])
    c.mv(f"join {reused} --name c")
    c.up()
    time.sleep(8)
    check(not hub.online("c"), "a second node got in with a single-use invite")
    wait(lambda: "already been used" in (c.status().get("turned_away") or ""), "c is told why", 20)
    check("membership" in c.mv("doctor", ok=False).stdout, "doctor should show why c is not admitted")
    # network key only
    raw = json.loads(base64.urlsafe_b64decode(invite(hub)[6:] + "=="))
    raw.pop("ticket"), raw.pop("admins")
    forged = "mesh1-" + base64.urlsafe_b64encode(json.dumps(raw).encode()).decode().rstrip("=")
    d = lab.node("d", [net])
    d.mv(f"join {forged} --name d")
    d.up()
    time.sleep(8)
    check(not hub.online("d"), "a node with only the network key got in")
    check("not admitted" in hub.log(), "refused attempts should be logged at the admin")
    wait(lambda: "needs an invite" in (d.status().get("turned_away") or ""), "d is told why", 20)
    # the ticket without the invite's one-time key: what every member sees in the claims
    raw = json.loads(base64.urlsafe_b64decode(invite(hub)[6:] + "=="))
    check(raw.pop("ticket_key", None), "invites of managed networks should carry the ticket's one-time key")
    stolen = "mesh1-" + base64.urlsafe_b64encode(json.dumps(raw).encode()).decode().rstrip("=")
    e = lab.node("e", [net])
    e.mv(f"join {stolen} --name e")
    e.up()
    time.sleep(8)
    check(not hub.online("e"), "a node got in with a ticket seen in the mesh, without the invite's key")
    wait(lambda: "prove" in (e.status().get("turned_away") or ""), "e is told why", 20)
    # expired: refused right away, the existing setup stays
    expired = invite(hub, "--expires 2s")
    time.sleep(4)
    before = c.sh("cat /etc/meshvpn/config.toml")
    p = c.mv(f"join --force {expired} --name c2", ok=False)
    check(p.returncode != 0 and "expired" in p.stderr, f"joining with an expired invite should fail: {p.stderr}")
    check(c.sh("cat /etc/meshvpn/config.toml") == before, "a refused join must not change the config")
    # admin-only actions
    check(a.mv("invite", ok=False).returncode != 0, "a member could invite")
    check(a.mv("ban b", ok=False).returncode != 0, "a member could ban")
    # admin changes
    hub.mv("admin add a")
    wait(lambda: a.mv("invite", ok=False).returncode == 0, "a can invite once it is admin", timeout=20)
    a.mv("admin rm hub")
    wait(lambda: hub.mv("invite", ok=False).returncode != 0, "hub can't invite after removal", timeout=20)


@test
def test_admin_changes(lab):
    """The admins changed since an invite was made, or while a node was away: the node takes the
    list that an admin it knows gives its word for, whoever signed it. Two lists of admins (they
    changed on both sides of a split) are reported, and joining again settles it."""
    net, (hub, b, c, s) = mesh(lab, ["hub", "b", "c", "s"])
    version = lambda n: n.mvj("admin status").get("version")  # noqa: E731
    v = version(hub)
    wait(lambda: version(s) == v and s.online("b") and s.online("c"), "s has the list and knows the others")
    old = invite(hub, "--uses 3")  # names hub as the only admin
    s.stop()
    hub.mv("admin add b")
    wait(lambda: b.mvj("admin status")["this_node_is_admin"], "b is admin", 20)
    b.mv("admin add c")  # signed by b
    wait(lambda: version(hub) == v + 2 and c.mvj("admin status")["this_node_is_admin"], "c is admin", 20)
    # A new node with the invite from before: its admin (hub) didn't sign the list in force.
    n1 = lab.node("n1", [net])
    n1.mv(f"join {old} --name n1")
    n1.up()
    wait(lambda: hub.online("n1") and version(n1) == v + 2, "n1 has the list b signed", 40)
    check(n1.mv("invite", ok=False).returncode != 0, "a member could invite")
    # A node that was away for both changes: the list it has knows hub only.
    s.up()
    wait(lambda: version(s) == v + 2, "s has the list b signed", 40)
    # The list in force signed by a node that is no admin any more (it removed itself).
    b.mv("admin rm b")
    wait(lambda: version(c) == v + 3 and version(hub) == v + 3, "b is no admin", 20)
    n2 = lab.node("n2", [net])
    n2.mv(f"join {invite(c)} --name n2")
    n2.up()
    wait(lambda: hub.online("n2") and version(n2) == v + 3, "n2 has the list b signed last", 40)
    st = n2.mvj("admin status")
    check(sorted(st["admins"]) == ["c", "hub"] and not st["this_node_is_admin"], f"n2's admins: {st}")
    check(n2.mv("admin enable", ok=False).returncode != 0, "admin enable in a managed network")
    for n in (hub, c, s, n1, n2):
        check("another list" not in str(n.status()["warnings"]), f"{n.name}: {n.status()['warnings']}")
    # Two lists: hub removes c while c is away, and c - alone - changes the admins too.
    others = [hub, b, s, n1, n2]
    c.stop()
    hub.mv("admin rm c")
    wait(lambda: all(version(n) == v + 4 for n in others), "c is no admin for the others", 30)
    for n in others:
        n.stop()
    c.up()
    c.mv("admin add s")
    check(version(c) == v + 4, "c has its own list")
    for n in others:
        n.up()
    wait(lambda: "c has another list of admins" in str(hub.status()["warnings"]), "hub reports c's list", 60)
    wait(lambda: "has another list of admins" in str(c.status()["warnings"]), "c reports the others' list", 60)
    check(hub.mvj("admin status")["admins"] == ["hub"], "hub keeps its list")
    # c joins again with an invite of the admin that is right.
    c.stop()
    c.mv(f"join --force {invite(hub)} --name c")
    c.up()
    wait(lambda: hub.online("c") and c.mvj("admin status")["admins"] == ["hub"], "c has hub's list", 40)
    # c is a new node now; the one it was counts as online for a moment longer.
    wait(lambda: "another list" not in str(hub.status()["warnings"]) and "another list" not in str(c.status()["warnings"]),
         "no warning any more", 150)


@test
def test_volume(lab):
    """A volume on three nodes, filled from network storage, read at /volumes/NAME on each: the
    same bytes - while copying, from the other nodes, with a node gone, after a restart; files
    copied in and out from a node outside the group, by a user with SSH access to the nodes
    only, owned by its account there, with their own permissions; removed; read-only."""
    _, storage, (a, b, c, pc) = storage_cluster(lab, ["a", "b", "c", "pc"], node_extra=ROOM)
    storage.sh("mkdir -p /export/ds/sub && cd /export/ds && for i in $(seq 1 300); do "
               "head -c $((i * 1000)) /dev/urandom > sub/f$i.bin; done && head -c 50000000 /dev/urandom > big.bin "
               "&& ln -s big.bin link && chmod 600 sub/f1.bin")
    total = 50_000_000 + sum(i * 1000 for i in range(1, 301))
    want = storage.sh("cd /export/ds && find . -type f | sort | xargs sha256sum")
    # Users: agent on pc may log in to a, b and c as agent; carol on pc may not.
    pc.sh("useradd -m carol")
    for u in ("agent", "carol"):
        pc.sh("ssh-keygen -q -t ed25519 -N '' -f ~/.ssh/id_ed25519", user=u)
    for n in (a, b, c):
        n.mv("ssh allow agent@pc --as agent")
    a.sh("useradd -m bob")
    p = b.mv("volume create ds --nodes a,b,c --from /mnt/storage/ds", ok=False)
    check(p.returncode != 0, "a member made a volume")
    p = a.mv("volume create local --nodes a,b,c --from /root", ok=False)
    check(p.returncode != 0 and "network file system" in p.stderr, f"a local directory as source: {p.stderr}")
    out = a.mv("volume create ds --nodes a,b,c --from /mnt/storage/ds")
    check("/volumes/ds" in out, out)

    def sums(n, d="/volumes/ds"):
        return n.sh(f"cd {d} && find . -type f | sort | xargs sha256sum", timeout=300)

    def here(n, name="ds"):
        for d in n.mvj("volume list")["volumes"]:
            if d["name"] == name:
                return d["here"]
        return None

    for n in (a, b, c):
        wait(lambda n=n: n.sh("test -f /volumes/ds/big.bin && echo y", ok=False).stdout.strip() == "y",
             f"{n.name}: /volumes/ds", 60)
    check(pc.sh("test -e /volumes/ds && echo y || echo n").strip() == "n", "mounted outside the group")
    check(sums(b) == want, "b reads other bytes while copying")
    for n in (a, b, c):
        wait(lambda n=n: (here(n) or {}).get("staged"), f"{n.name} copied its share", 120)
    shares = [here(n)["owned_bytes"] for n in (a, b, c)]
    check(sum(shares) == total and min(shares) > 0, f"shares {shares} of {total}")
    check(sums(c) == want, "c reads other bytes")
    check(here(c)["read_remote_bytes"] > 0, f"c read nothing from the others: {here(c)}")
    # The storage's owners and modes: a user reads what the storage would let it.
    check(a.sh("wc -c < /volumes/ds/sub/f7.bin", user="agent").strip() == "7000", "a user can't read it")
    check(a.sh("cat /volumes/ds/sub/f1.bin > /dev/null", user="agent", ok=False).returncode != 0,
          "a user reads root's private file")
    check(a.sh("touch /volumes/ds/x", ok=False).returncode != 0, "the volume is writable through the mount")
    # Copied in from a node outside the group, by agent, two copies: on every node at once.
    pc.sh("mkdir -p up/run1 && head -c 9000000 /dev/urandom > up/run1/ckpt.bin && chmod 600 up/run1/ckpt.bin "
          "&& echo hi > up/run1/log.txt", user="agent")
    # (pc publishes agent's key within half a minute)
    wait(lambda: pc.sh("meshvpn volume cp up/run1 ds:results", user="agent", ok=False).returncode == 0,
         "agent copies in", 90)
    up = pc.sh("cd up && sha256sum run1/ckpt.bin run1/log.txt", user="agent")
    for n in (a, b, c):
        wait(lambda n=n: n.sh("test -f /volumes/ds/results/run1/log.txt && echo y", ok=False).stdout.strip() == "y",
             f"{n.name} sees the files copied in", 30)
        check(n.sh("cd /volumes/ds/results && sha256sum run1/ckpt.bin run1/log.txt", user="agent") == up,
              f"{n.name}: other bytes")
        check(n.sh("stat -c '%U %a' /volumes/ds/results/run1/ckpt.bin").strip() == "agent 600", f"{n.name}: owner, mode")
    check(a.sh("cat /volumes/ds/results/run1/ckpt.bin > /dev/null", user="bob", ok=False).returncode != 0,
          "bob reads agent's private file")
    check(a.sh("wc -c < /volumes/ds/results/run1/log.txt", user="bob").strip() == "3", "bob can't read a public file")
    # Without SSH access to the nodes: nothing.
    p = pc.sh("meshvpn volume cp /etc/hostname ds:x", user="carol", ok=False)
    check(p.returncode != 0 and "SSH access" in p.stderr, f"carol copied in: {p.stdout}{p.stderr}")
    p = pc.sh("meshvpn volume cp ds:results /tmp/c", user="carol", ok=False)
    check(p.returncode != 0, "carol copied out")
    # A user copies in only what it can read, and replaces and removes only its own files.
    p = pc.sh("meshvpn volume cp /etc/shadow ds:", user="agent", ok=False)
    check(p.returncode != 0, "agent copied root's /etc/shadow in")
    p = pc.sh("meshvpn volume rm ds:big.bin", user="agent", ok=False)
    check(p.returncode != 0 and "not yours" in p.stderr, f"agent removed root's file: {p.stderr}")
    # Replaced: the new content everywhere.
    pc.sh("echo again > up/run1/log.txt", user="agent")
    pc.sh("meshvpn volume cp up/run1/log.txt ds:results/run1", user="agent")
    wait(lambda: a.sh("cat /volumes/ds/results/run1/log.txt").strip() == "again", "a sees the new file", 30)
    # Out again, onto a node outside the group: the user's files, only what it may read.
    pc.sh("meshvpn volume cp ds:results down", user="agent")
    check(pc.sh("cd down && sha256sum results/run1/ckpt.bin", user="agent").split()[0] == up.split()[0],
          "copied out: other bytes")
    check(pc.sh("stat -c %U down/results/run1/ckpt.bin", user="agent").strip() == "agent", "copied out as root")
    p = pc.sh("meshvpn volume cp ds:sub down", user="agent", ok=False)
    check(p.returncode != 0 and "permission denied" in p.stderr, f"agent copied root's private file out: {p.stderr}")
    # b gone: its share of the storage's files comes from the storage, the copied-in files from
    # their second copy.
    b.stop()
    check(a.sh("cd /volumes/ds && find . -type f ! -path './results/*' | sort | xargs sha256sum", timeout=300) == want,
          "a reads other bytes with b gone")
    check(a.sh("sha256sum < /volumes/ds/results/run1/ckpt.bin").split()[0] == up.split()[0],
          "a: copied-in file with b gone")
    check(here(a)["read_source_bytes"] > 0, f"a read nothing from the storage: {here(a)}")
    # b again: what it had is still on its disk.
    b.up()
    wait(lambda: (here(b) or {}).get("staged"), "b back", 60)
    check(here(b)["staged_bytes"] == here(b)["owned_bytes"], f"b: {here(b)}")
    check(sums(b) == sums(c), "b reads other bytes after a restart")
    # a gone, which keeps the file list: b takes over (c takes it as its lead); back, a takes it
    # back with what changed meanwhile.
    check(here(c)["lead"] == "a" and here(a)["leading"], f"a keeps the list: {here(a)}")
    a.stop()
    pc.sh("echo while-away > up/away.txt", user="agent")
    wait(lambda: pc.sh("meshvpn volume cp up/away.txt ds:results", user="agent", ok=False).returncode == 0,
         "copied in with a gone", 60)
    check(here(c)["lead"] == "b" and here(b)["leading"], f"b keeps the list: {here(b)}")
    wait(lambda: c.sh("cat /volumes/ds/results/away.txt", ok=False).stdout.strip() == "while-away", "c sees it", 30)
    a.up()
    wait(lambda: (here(a) or {}).get("leading"), "a keeps the list again", 60)
    check(a.sh("cat /volumes/ds/results/away.txt").strip() == "while-away", "a lost what changed while it was away")
    wait(lambda: here(b)["lead"] == "a" and not here(b)["leading"], "b follows a again", 20)
    pc.sh("meshvpn volume rm ds:results", user="agent")
    wait(lambda: a.sh("test -e /volumes/ds/results && echo y || echo n").strip() == "n", "results removed", 30)
    a.mv("volume delete ds")
    for n in (a, b, c):
        wait(lambda n=n: n.sh("mountpoint -q /volumes/ds && echo y || echo n").strip() == "n"
             and n.sh("ls /var/lib/meshvpn/volumes 2>/dev/null | wc -l").strip() == "0", f"{n.name}: removed", 30)


@test
def test_volume_rootless(lab):
    """A volume on a rootless node too (mounted with fusermount3 at ~/volumes), and files copied
    in by a rootless node."""
    net, (hub, a) = mesh(lab, ["hub", "a"], extra=FUSE + ROOM)
    pc = lab.node("pc", [net], caps=False, extra=FUSE + ["--tmpfs", "/home/agent/.cache:size=4g,mode=0777"])
    pc.sh("chmod 666 /dev/fuse")
    pc.sh("ssh-keygen -q -t ed25519 -N '' -f ~/.ssh/id_ed25519", user="agent")
    pc.mv(f"join {invite(hub)} --name pc", user="agent")
    run(["docker", "exec", "-d", "-u", "agent", "-w", "/home/agent", pc.c, "sh", "-c", "meshvpn up >> /tmp/meshvpn.log 2>&1"])
    wait(lambda: hub.online("pc") and a.online("pc"), "pc online")
    for n in (hub, a):
        n.mv("ssh allow agent@pc --as agent")
    hub.mv("volume create scratch --nodes hub,pc,a --copies 2")
    wait(lambda: pc.sh("test -d /home/agent/volumes/scratch && mountpoint -q /home/agent/volumes/scratch && echo y",
                       user="agent", ok=False).stdout.strip() == "y", "mounted on the rootless node", 60)
    pc.sh("mkdir -p data && for i in 1 2 3 4 5; do head -c 6000000 /dev/urandom > data/p$i.bin; done", user="agent")
    wait(lambda: pc.mv("volume cp data scratch:", user="agent", ok=False).returncode == 0, "copied in", 90)
    want = pc.sh("cd data && sha256sum p*.bin", user="agent")
    wait(lambda: hub.sh("cd /volumes/scratch/data 2>/dev/null && sha256sum p*.bin", ok=False).stdout == want,
         "hub reads what the rootless node copied in", 60)
    # pc follows the list hub keeps (within seconds).
    wait(lambda: pc.sh("cd volumes/scratch/data 2>/dev/null && sha256sum p*.bin", user="agent", ok=False).stdout == want,
         "pc reads what it copied in", 30)
    wait(lambda: a.sh("cd /volumes/scratch/data 2>/dev/null && sha256sum p*.bin", ok=False).stdout == want,
         "a reads it", 30)
    # pc gone: every chunk has a second copy on hub or a.
    pc.sh("pkill -u agent -x meshvpn; true")
    check(a.sh("cd /volumes/scratch/data && sha256sum p*.bin", timeout=120) == want, "a: other bytes with pc gone")


@test
def test_admin_trust(lab):
    """Open network: admin enable on one node doesn't make it everyone's admin; each other node
    applies it once its owner confirms (admin trust). A restarted node keeps a roster that
    another admin changed since."""
    net = lab.network("net")
    hub = lab.node("hub", [net])
    hub.mv(f"init --open --name hub --endpoint {hub.c}:7870")
    hub.up()
    a, b = lab.node("a", [net]), lab.node("b", [net])
    for n in (a, b):
        n.mv(f"join {invite(hub)} --name {n.name}")
        n.up()
        wait(lambda n=n: hub.online(n.name), f"{n.name} online")
    wait(lambda: a.online("b"), "a sees b")
    check(not hub.mvj("admin status")["managed"], "init --open should be open")
    out = a.mv("admin enable")
    check("admin trust a" in out, out)
    wait(lambda: any("admin trust a" in w for w in hub.status().get("warnings") or []), "hub sees the waiting roster", 30)
    check(not hub.mvj("admin status")["managed"] and not b.mvj("admin status")["managed"],
          "a node made itself admin of the others without their confirmation")
    check("admin trust a" in hub.mv("admin status"), "admin status names the waiting roster")
    check("trusted as admin" in b.mv("admin trust hub"), "trusting a node without a roster yet")
    check(not b.mvj("admin status")["managed"], "b managed without a's roster")
    out = hub.mv("admin trust a")
    check("managed here now" in out and "admins: a" in out, out)
    b.mv("admin trust a")
    wait(lambda: b.mvj("admin status")["managed"], "b managed after confirming", 20)
    check(b.status()["admins"] == ["a"] and hub.online("b") and a.online("hub"), "all still in")
    # Changes signed by another admin; b keeps the newest roster across a restart.
    a.mv("admin add hub")
    wait(lambda: hub.status()["is_admin"], "hub is an admin", 30)
    hub.mv("admin add b")
    wait(lambda: set(b.status()["admins"]) == {"a", "hub", "b"}, "b sees three admins", 30)
    b.stop()
    b.up()
    wait(lambda: hub.online("b"), "b back", 60)
    st = b.mvj("admin status")
    check(st["managed"] and st["version"] == 3 and st["this_node_is_admin"], f"b after a restart: {st}")
    # a has no trusted admins (it made the network managed, like the node that ran init).
    a.stop()
    a.up()
    wait(lambda: hub.online("a"), "a back", 60)
    st = a.mvj("admin status")
    check(st["managed"] and st["version"] == 3, f"a after a restart: {st}")


@test
def test_dial_limits(lab):
    """A record naming somebody else's addresses: the other nodes connect to a few of them, once
    each (no handshake there: not dialed again for a long time), not to all of them again and
    again while the node is offline."""
    net = lab.network("net")
    victim = lab.node("victim", [net], caps=False, install=False)
    victim.sh("""cat > /tmp/v.py <<'PY'
import socket, selectors, sys
sel = selectors.DefaultSelector()
for p in range(9001, 9011):
    s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("0.0.0.0", p)); s.listen(64); sel.register(s, selectors.EVENT_READ, p)
log = open("/tmp/hits", "a", buffering=1)
while True:
    for key, _ in sel.select():
        c, a = key.fileobj.accept()
        log.write(f"{a[0]} {key.data}\\n")
        try: c.sendall(b"HTTP/1.0 400 nope\\r\\n\\r\\n")
        except OSError: pass
        c.close()
PY
nohup python3 /tmp/v.py >/dev/null 2>&1 &""")
    vip = victim.sh("hostname -i").strip().split()[0]
    hub = lab.node("hub", [net])
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    a, b = lab.node("a", [net]), lab.node("b", [net])
    eps = " ".join(f"--endpoint {vip}:{p}" for p in range(9001, 9011))
    a.mv(f"join {invite(hub)} --name a {eps}")
    b.mv(f"join {invite(hub)} --name b")
    for n in (a, b):
        n.up()
        wait(lambda n=n: hub.online(n.name), f"{n.name} online")
    wait(lambda: b.online("a"), "b sees a")
    a.stop()
    time.sleep(80)
    hits = victim.sh("cat /tmp/hits 2>/dev/null; true").split("\n")
    hits = [h for h in hits if h.strip()]
    per = {}
    for h in hits:
        per[h] = per.get(h, 0) + 1
    check(hits, "the nodes should still try a's addresses")
    check(len(hits) <= 16, f"{len(hits)} connections to the addresses in a's record: {sorted(per.items())}")
    check(all(v == 1 for v in per.values()), f"an address dialed again after it answered without a handshake: {per}")


@test
def test_leave(lab):
    """Leaving a network: the others forget the node; leaving the first network makes the next
    one the first; the last admin has to make another node admin first; status names the admins."""
    net, (hub, a, b) = mesh(lab, ["hub", "a", "b"])
    st = hub.status()
    check(st["admins"] == ["hub"] and st["is_admin"], f"admins at the hub: {st['admins']}")
    check("admins:       hub (this node)" in hub.mv("status"), "status shows the admin")
    st = a.status()
    check(st["admins"] == ["hub"] and not st["is_admin"], f"admins at a: {st['admins']}")
    check((a.peer("hub") or {}).get("admin") and not (a.peer("b") or {}).get("admin"), "admin flag per node")
    wait(lambda: a.online("b") and b.online("a"), "a and b see each other")
    # a is also in a second network; it leaves its first one, which the others forget.
    net2 = lab.network("two")
    hub2 = lab.node("hub2", [net2])
    hub2.mv(f"init --name hub2 --network lab --endpoint {hub2.c}:7870")
    hub2.up()
    run(["docker", "network", "connect", net2, a.c])
    a.mv(f"join {invite(hub2)} --name a")
    run(["docker", "exec", "-d", a.c, "sh", "-c", "meshvpn --net lab up >> /var/log/meshvpn-lab.log 2>&1"])
    wait(lambda: hub2.online("a"), "a online in the second network", 60)
    out = a.mv("leave --yes", timeout=90)
    check("told the network" in out and "left network mesh" in out and "lab is now this machine's first" in out, out)
    wait(lambda: hub.peer("a") is None and b.peer("a") is None, "a forgotten in the first network", 30)
    check([n["name"] for n in a.mvj("networks")] == ["lab"], f"networks: {a.mvj('networks')}")
    wait(lambda: a.sh("meshvpn status >/dev/null 2>&1 && echo ok", ok=False).stdout.strip() == "ok", "lab runs as the first network", 30)
    check(a.status()["network"] == "lab", f"a's network: {a.status()['network']}")
    wait(lambda: a.online("hub2") and hub2.online("a"), "a back in lab", 60)
    wait(lambda: ping(a, "hub2.mesh"), "names of lab are <node>.mesh now", 30)
    check("hub.mesh" not in a.sh("cat /etc/hosts"), "the first network's names are gone")
    # The only admin can't leave; once there is another one, it can.
    p = hub.mv("leave --yes", ok=False)
    check(p.returncode != 0 and "only admin" in p.stdout + p.stderr, f"last admin: {p.stdout}{p.stderr}")
    check(hub.status()["admins"] == ["hub"] and hub.online("b"), "still in after the refusal")
    hub.mv("admin add b")
    wait(lambda: set(b.status()["admins"]) == {"hub", "b"}, "b is an admin too", 30)
    out = hub.mv("leave --yes", timeout=90)
    check("admins now: b" in out, out)
    wait(lambda: b.status()["admins"] == ["b"] and b.peer("hub") is None, "b the only admin, hub forgotten", 30)
    check(hub.sh("test -e /etc/meshvpn/config.toml", ok=False).returncode != 0, "hub's configuration is gone")
    check(b.status()["is_admin"], "b is admin")


@test
def test_witness(lab):
    """A member that was offline while someone joined accepts the newcomer after the invite expired."""
    net, (hub, a) = mesh(lab, ["hub", "a"])
    a.stop()
    n = lab.node("n", [net])
    n.mv(f"join {invite(hub, '--expires 8s')} --name n")
    n.up()
    wait(lambda: hub.online("n"), "n admitted")
    time.sleep(12)
    a.up()
    wait(lambda: a.online("n"), "a accepts n via the hub's witness", timeout=60)


@test
def test_ban(lab):
    """Ban rotates the key; an offline member catches up; the banned node can't come back."""
    net, (hub, a, bad) = mesh(lab, ["hub", "a", "bad"])
    pre_ban = invite(hub)
    a.stop()
    out = hub.mv("ban bad")
    check("banned bad" in out, out)
    wait(lambda: not hub.online("bad"), "bad dropped")
    a.up()
    wait(lambda: a.online("hub"), "a reconnects after the key change", timeout=60)
    # The new key is saved right after the reconnect, not necessarily before.
    wait(lambda: a.sh("grep -c '^key_version = 1' /etc/meshvpn/config.toml", ok=False).stdout.strip() == "1",
         "a saves the new key", 15)
    # An unused invite from before the ban carries the old key: worthless now, even with a new identity.
    bad.stop()
    bad.mv(f"join --force {pre_ban} --name sneaky")
    bad.up()
    time.sleep(10)
    check(not hub.online("sneaky"), "a banned machine got back in with an invite from before the ban")
    wait(lambda: "key changed" in (bad.status().get("turned_away") or ""), "sneaky is told why", 20)
    # A fresh invite from the admin works (that is the admin's decision).
    bad.stop()
    bad.mv(f"join --force {invite(hub)} --name newcomer")
    bad.up()
    wait(lambda: hub.online("newcomer"), "a new invite after the ban works", timeout=40)


@test
def test_forget(lab):
    """Forgetting an offline node: signed, so in a managed network only an admin's reaches every node."""
    net, (hub, a, b, gone, lap) = mesh(lab, ["hub", "a", "b", "gone", "lap"])
    gone.mv("tag add server")
    wait(lambda: all(n.online("gone") and n.online("lap") for n in (a, b)), "gone known everywhere", 40)
    wait(lambda: any(p["name"] == "gone" and "server" in p.get("tags", []) for p in a.status()["peers"]),
         "a sees the tag of gone", 40)
    knows = lambda n, name="gone": any(p["name"] == name for p in n.status()["peers"])
    gone.stop()
    lap.stop()
    wait(lambda: not hub.online("gone") and not a.online("gone") and not b.online("gone") and not a.online("lap"),
         "gone offline", 150)
    # A member: only here. --offline-since leaves nodes that went away only recently.
    out = a.mv("forget --offline-since 1h")
    check("no node has been offline that long" in out and knows(a), out)
    check(a.mv("forget --offline-since 7x", ok=False).returncode != 0, "a bad duration is refused")
    check(a.mv("forget --offline-since 1h gone", ok=False).returncode != 0, "a name with --offline-since is refused")
    out = a.mv("forget --offline-since 1s tag:nope")
    check("no node with tag nope has been offline that long" in out, out)
    time.sleep(3)  # offline for longer than 1 s
    # Only the tagged one: the laptop (a person's machine) stays.
    out = a.mv("forget --offline-since 1s tag:server")
    check("forgot gone here" in out and "lap" not in out and knows(a, "lap"), out)
    check(not knows(a), "a forgot it")
    time.sleep(5)
    check(knows(b) and knows(hub), "a member's forget reached the others")
    # The admin: everywhere.
    out = hub.mv("forget gone")
    check("on every node" in out, out)
    wait(lambda: not knows(b), "the admin's forget reaches b", 20)


@test
def test_names(lab):
    """Who has a name: a node that is online keeps it, a client never gets a node's, a machine set up again gets its own back; wpad never goes in as a plain name."""
    net, (hub, x, gpu1) = mesh(lab, ["hub", "x", "gpu1"])

    def named(n, name):
        """The IPv4 address `name` has in n's /etc/hosts."""
        for line in n.sh("cat /etc/hosts").splitlines():
            f = line.split()
            if len(f) > 1 and "." in f[0] and name in f[1:]:
                return f[0]
        return None

    def online(n, ip):
        return any(p["ip"] == ip and p["online"] for p in n.status()["peers"])

    ip1, ipx = gpu1.ip(), x.ip()
    wait(lambda: named(hub, "gpu1") == ip1, "gpu1 by name", 30)
    wait(lambda: named(x, "gpu1") == ip1, "x knows gpu1", 30)
    # Another node (admitted before gpu1, and with a newer record) calls itself gpu1 too
    # (`meshvpn rename` refuses a name that is taken; its configuration doesn't).
    p = x.mv("rename gpu1", ok=False)
    check("already called gpu1" in p.stdout + p.stderr, "rename to a name that is taken")
    x.stop()
    x.sh("sed -i 's/^name = \"x\"/name = \"gpu1\"/' /etc/meshvpn/config.toml")
    x.up()
    wait(lambda: any(f[0] == ipx and f[-1].startswith("gpu1-") for f in map(str.split, hub.sh("cat /etc/hosts").splitlines()) if f),
         "the second gpu1 is known by name and id", 30)
    time.sleep(12)
    check(named(hub, "gpu1") == ip1 and named(hub, "gpu1.mesh") == ip1, f"an online node lost its name: {hub.sh('cat /etc/hosts')}")
    x.stop()
    x.sh("sed -i 's/^name = \"gpu1\"/name = \"x\"/' /etc/meshvpn/config.toml")
    x.up()
    wait(lambda: named(hub, "x") == ipx, "x has its name back", 30)
    # A user's computer of that name.
    laptop = lab.node("laptop", [net])
    laptop.mv(f"join {hub.mvj('invite --client alice --client-for 10m')['invite']} --name gpu1")
    laptop.up()
    ipl = laptop.ip()
    wait(lambda: online(hub, ipl), "the client is in", 40)
    check(named(hub, "gpu1") == ip1, "a client took an online node's name")
    # The node goes offline: the client still doesn't get the name...
    gpu1.stop()
    wait(lambda: not online(hub, ip1), "gpu1 offline", 150)
    time.sleep(12)
    check(named(hub, "gpu1") == ip1 and online(hub, ipl), f"a client took an offline node's name: {hub.sh('cat /etc/hosts')}")
    # ...but the machine set up again does (a new identity, the same name).
    again = lab.node("gpu1new", [net])
    again.mv(f"join {invite(hub)} --name gpu1")
    again.up()
    ip2 = again.ip()
    wait(lambda: named(hub, "gpu1") == ip2, "the machine set up again has its name", 60)
    # It has the name now: the old identity coming back doesn't take it (though admitted first).
    gpu1.up()
    wait(lambda: online(hub, ip1), "the old gpu1 is back", 60)
    time.sleep(12)
    check(named(hub, "gpu1") == ip2, f"the name went back to the old identity: {hub.sh('cat /etc/hosts')}")
    # Names that programs look up on their own: with .mesh only, on every node.
    x.mv("rename wpad")
    wait(lambda: named(hub, "wpad.mesh") == ipx and named(x, "wpad.mesh") == ipx, "wpad.mesh is known", 30)
    check(named(hub, "wpad") is None and named(x, "wpad") is None, f"wpad as a plain name: {hub.sh('cat /etc/hosts')}")
    check(ping(hub, "wpad.mesh"), "wpad.mesh doesn't answer")


@test
def test_stale_admission(lab):
    """An admission no member saw in its first hour: made anew while the invite is valid; after that, joining with a new invite works while meshvpn runs."""
    net = lab.network("net")
    hub = lab.node("hub", [net])
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    # The invite is still valid: the node makes a new admission once a member finds its own too old.
    a = lab.node("a", [net])
    a.mv(f"join {invite(hub)} --name a")
    a.up(env="MESHVPN_TEST_STALE_CLAIM=1")
    wait(lambda: hub.online("a"), "a is admitted with a new admission", 90)
    log = a.sh("cat /var/log/meshvpn.log")
    check("too old" in log and "made a new one from the invite" in log, f"a should have renewed its admission:\n{log[-2000:]}")
    # The invite has expired as well: turned away until joined again with a new one - while running.
    b = lab.node("b", [net])
    b.mv(f"join {invite(hub, '--expires 15s')} --name b")
    time.sleep(16)
    b.up(env="MESHVPN_TEST_STALE_CLAIM=1")
    wait(lambda: "too old" in (b.status().get("turned_away") or ""), "b is turned away", 60)
    check(not hub.online("b"), "b must not be in with a stale admission and an expired invite")
    check("admitted" in b.mv(f"join {invite(hub)}"), "joining again while running")
    wait(lambda: hub.online("b"), "b is admitted after joining again while meshvpn runs", 90)


@test
def test_clients(lab):
    """A user's computer joins as a client for a time: reaches the nodes, relays nothing, is dropped when its time is up, renews."""
    net, (hub, a) = mesh(lab, ["hub", "a"])
    laptop = lab.node("laptop", [net])
    inv = json.loads(hub.mv("--json invite --client alice --client-for 75s"))
    check(inv["client_until_ms"], f"a client invite: {inv}")
    laptop.mv(f"join {inv['invite']} --name alice-laptop")
    laptop.up()
    wait(lambda: hub.online("alice-laptop") and a.online("alice-laptop"), "the client is in", 40)
    check(ping(laptop, "a.mesh"), "the client reaches a")
    # While it is in, it fetches what the nodes share.
    a.sh("mkdir -p /data/ds && head -c 300000 /dev/urandom > /data/ds/f")
    oid = a.mvj("share /data/ds")["id"]
    wait(lambda: any(o["id"] == oid for o in laptop.mvj("objects")), "the client sees the object", 30)
    laptop.mvj(f"fetch {oid} /srv")
    check(sha(laptop, "/srv/ds") == sha(a, "/data/ds"), "the client's fetch")
    check("(client: alice)" in hub.mv("status"), "status marks the client")
    st = laptop.status()
    check(st["client"]["user"] == "alice", f"the client knows it is one: {st.get('client')}")
    check("alice's computer" in laptop.mv("status"), "and says so")
    # Its time is up: every node drops it, and it can't reach anyone.
    wait(lambda: not hub.online("alice-laptop") and not a.online("alice-laptop"), "the client is dropped when its time is up", 120)
    check(not ping(laptop, "a.mesh", count=1), "an expired client still reaches a")
    # It still has the network key, and a is on its LAN: the key alone opens nothing.
    p = laptop.mv(f"fetch {oid} /srv2", ok=False, timeout=120)
    check(p.returncode != 0 and laptop.sh("ls /srv2/ds 2>/dev/null | wc -l").strip() == "0",
          f"an expired client fetched a shared object: {p.stdout}{p.stderr}")
    check("renew" in laptop.mv("status"), "the client is told to renew")
    # Renewal: a new client invite for the same computer, same identity.
    old_id = laptop.status()["id"]
    inv = json.loads(hub.mv("--json invite --client alice --client-for 10m"))
    out = laptop.mv(f"join {inv['invite']}")
    check("client until" in out, f"renewed: {out}")
    wait(lambda: hub.online("alice-laptop"), "the renewed client is back", 60)
    check(laptop.status()["id"] == old_id and ping(laptop, "a.mesh"), "the same identity, reaching a again")
    # Nobody routes through a client.
    routes = a.status()["peers"]
    check(all("relay via alice-laptop" not in p["path"] for p in routes), f"routes through the client: {routes}")


@test
def test_nat_traversal(lab):
    """Two clients behind separate NAT routers get a direct UDP path; falls back when UDP is blocked."""
    pub = lab.network("pub", subnet="198.51.100.0/24")
    nets = {x: lab.network(f"lan{x}", internal=True) for x in "AB"}
    hub = lab.node("hub", [pub], ip="198.51.100.10")
    routers, clients = {}, {}
    for x in "AB":
        r = lab.node(f"nat{x}", [pub, nets[x]], caps=False, net_admin=True,
                     sysctls=["net.ipv4.ip_forward=1"], install=False)
        out_if = r.sh("ip -o -4 addr | awk '/198.51.100/ {print $2}'").strip()
        pub_ip = r.net_ip(pub)
        # A typical home router: one public port per internal port, unsolicited packets dropped.
        r.sh(f"""
            iptables -t nat -A POSTROUTING -o {out_if} -p udp --sport 7870 -j SNAT --to-source {pub_ip}:7870
            iptables -t nat -A POSTROUTING -o {out_if} -j MASQUERADE
            iptables -A INPUT -i {out_if} -m conntrack --ctstate NEW,INVALID -j DROP
        """)
        routers[x] = r
        c = lab.node(f"client{x.lower()}", [nets[x]])
        c.sh(f"ip route add default via {r.net_ip(nets[x])}")
        clients[x] = c
    hub.mv(f"init --name hub --endpoint 198.51.100.10:7870")
    hub.up()
    for c in clients.values():
        c.mv(f"join {invite(hub)} --name {c.name}")
        c.up()
    a, b = clients["A"], clients["B"]
    wait(lambda: a.online("clientb"), "clients see each other", timeout=60)
    wait(lambda: "UDP" in (a.peer("clientb") or {}).get("path", ""), "direct UDP path between the NATs", timeout=90)
    bip = b.ip()
    # works without the hub
    hub.stop()
    time.sleep(3)
    check(ping(a, bip, 3), "direct path broke without the hub")
    hub.up()
    wait(lambda: a.online("hub"), "hub back")
    # block UDP between the routers: falls back to the relay
    b_pub = routers["B"].net_ip(pub)
    routers["A"].sh(f"iptables -I FORWARD -p udp -s {b_pub} -j DROP; iptables -I FORWARD -p udp -d {b_pub} -j DROP")
    a.sh(f"ping -c 200 -i 0.2 {bip} >/dev/null 2>&1 &")
    wait(lambda: "relay" in (a.peer("clientb") or {}).get("path", ""), "fallback to the relay", timeout=30)
    # The other side notices a few seconds later (once our traffic reaches it over the relay).
    wait(lambda: ping(a, bip, 2), "connectivity over the relay", timeout=30)


@test
def test_rendezvous(lab):
    """The hub gets a new address; a node that only dials out finds it again through the DHT."""
    if not os.environ.get("MESHVPN_E2E_INTERNET"):
        print("  (skipped: uses the public BitTorrent DHT - set MESHVPN_E2E_INTERNET=1)")
        return
    net = lab.network("pub", subnet="198.51.103.0/24")
    hub = lab.node("hub", [net], ip="198.51.103.10")
    b = lab.node("b", [net])
    dht_on = "sed -i 's/^dht = false$/dht = true/' /etc/meshvpn/config.toml && grep -q '^dht = true$' /etc/meshvpn/config.toml"
    hub.mv("init --name hub")
    hub.sh(dht_on)
    hub.up()
    b.mv(f"join {invite(hub)} --name b --no-listen")
    b.sh(dht_on)
    b.up()
    wait(lambda: hub.online("b"), "b online")
    check(not (b.status().get("rendezvous") is None), "rendezvous on with dht = true")
    wait(lambda: "published 198.51.103.10:7870" in (hub.status().get("rendezvous") or ""),
         "hub's entry in the DHT", timeout=180, interval=3)
    # A new address from the provider: everything b knows about the hub is out of date.
    hub.stop()
    run(["docker", "network", "disconnect", net, hub.c])
    run(["docker", "network", "connect", "--ip", "198.51.103.20", net, hub.c])
    hub.up()
    wait(lambda: "published 198.51.103.20:7870" in (hub.status().get("rendezvous") or ""),
         "hub's new entry", timeout=180, interval=3)
    # Not just "online": b still counts the hub as online for a while after its last record.
    wait(lambda: "198.51.103.20" in (b.peer("hub") or {}).get("path", ""),
         "b connected to the hub at its new address", timeout=300, interval=3)
    check("rendezvous: hub" in b.log(), "found through the rendezvous")


def nostr_relay(lab, networks, auth=False):
    """A Nostr relay (tests/e2e/fixtures/nostr_relay.py) on ws://<container>:7777 and an HTTP
    proxy on :3128; returns (node, relay URL)."""
    relay = lab.node("relay", networks, caps=False, install=False)
    run(["docker", "cp", os.path.join(os.path.dirname(os.path.abspath(__file__)), "fixtures", "nostr_relay.py"),
         f"{relay.c}:/nostr_relay.py"])
    run(["docker", "exec", "-d", relay.c, "sh", "-c",
         f"python3 /nostr_relay.py --port 7777 {'--auth' if auth else ''} > /relay.log 2>&1"])
    run(["docker", "exec", "-d", relay.c, "sh", "-c", "python3 /nostr_relay.py --connect-proxy 3128 > /proxy.log 2>&1"])
    wait(lambda: "relay on" in relay.sh("cat /relay.log") and "proxy on" in relay.sh("cat /proxy.log"), "relay running", 20)
    return relay, f"ws://{relay.c}:7777"


@test
def test_nostr_rendezvous(lab):
    """The hub gets a new address; a node that only dials out, and reaches the relay only through
    an HTTP proxy, finds it again through a Nostr relay that wants a login (NIP-42)."""
    net = lab.network("pub", subnet="198.51.104.0/24")
    relay, url = nostr_relay(lab, [net], auth=True)
    hub = lab.node("hub", [net], ip="198.51.104.10")
    b = lab.node("b", [net])
    env = f"MESHVPN_TEST_NOSTR_RELAYS={url}"
    hub.mv("init --name hub")
    hub.up(env)
    b.mv(f"join {invite(hub)} --name b --no-listen")
    # b gets to the relay only through the proxy.
    b.sh(f"iptables -A OUTPUT -p tcp -d {relay.net_ip(net)} --dport 7777 -j REJECT")
    b.up(f"{env} http_proxy=http://{relay.c}:3128")
    wait(lambda: hub.online("b"), "b online")
    check("Nostr rendezvous is on" in b.mv("nostr"), "on by default")
    wait(lambda: "published 198.51.104.10:7870" in (hub.status().get("rendezvous") or ""),
         "hub's entry at the relay", timeout=120, interval=2)
    r = hub.status()["rendezvous"]
    check(r.startswith("Nostr,") and "at 1 of 1 Nostr relays" in r, f"status: {r}")
    log = relay.sh("cat /relay.log")
    check('"kind": 30078' in log, "events at the relay")
    check("198.51.104.10" not in log and '"hub"' not in log, "the relay sees no addresses or names")
    # A new address from the provider: everything b knows about the hub is out of date.
    hub.stop()
    run(["docker", "network", "disconnect", net, hub.c])
    run(["docker", "network", "connect", "--ip", "198.51.104.20", net, hub.c])
    hub.up(env)
    wait(lambda: "published 198.51.104.20:7870" in (hub.status().get("rendezvous") or ""),
         "hub's new entry", timeout=120, interval=2)
    wait(lambda: "198.51.104.20" in (b.peer("hub") or {}).get("path", ""),
         "b connected to the hub at its new address", timeout=300, interval=3)
    check("rendezvous: hub" in b.log(), "found through the rendezvous")
    check("7777" in relay.sh("cat /proxy.log"), "b went through the proxy")
    # Switched off: no rendezvous in status.
    b.stop()
    check("applies when meshvpn starts" in b.mv("nostr off"), "switched off")
    b.up(f"{env} http_proxy=http://{relay.c}:3128")
    check(b.status().get("rendezvous") is None and "is off" in b.mv("nostr"), "off")


@test
def test_join_nostr(lab):
    """A new node joins although neither it nor the inviting node can be reached: they meet
    through a Nostr relay (the invite's join slot) and hole punching over IPv6."""
    na, nb = lab.network("a4"), lab.network("b4")
    v6 = lab.network("v6", ipv6_only=True, subnet="2001:db8:7a::/64")
    relay, url = nostr_relay(lab, [na, nb])
    a, b = lab.node("a", [na, v6]), lab.node("b", [nb, v6])
    for n in (a, b):
        n.sh("""
            ip6tables -A INPUT -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
            ip6tables -A INPUT -p ipv6-icmp -j ACCEPT
            ip6tables -A INPUT -i lo -j ACCEPT
            ip6tables -A INPUT -j DROP
        """)
    env = f"MESHVPN_TEST_NOSTR_RELAYS={url}"
    a.mv("init --name a")
    a.up(env)
    inv = invite(a)
    body = inv.strip().removeprefix("mesh1-")
    data = json.loads(base64.urlsafe_b64decode(body + "=" * (-len(body) % 4)))
    hint = data.get("join") or {}
    check(hint.get("v6") and hint.get("nostr") and not hint.get("dht"), f"the invite carries a Nostr join hint: {hint}")
    b.mv(f"join {inv} --name b")
    b.up(env)
    wait(lambda: a.online("b") and b.online("a"), "b joined", timeout=180, interval=2)
    check("Nostr relays" in b.log(), "b waited at the join slot on the relay")
    check("hole punching: TCP link" in a.log() + b.log(), "the link came from hole punching")
    check(ping(b, "a.mesh", 3), "traffic between them")


@test
def test_newcomer_nostr(lab):
    """A node joins from outside while every member is behind a firewall that lets nothing in
    (the invite's addresses are out of its reach): it tells the members through a Nostr relay
    where it is, and a member connects out to it."""
    net = lab.network("pub", subnet="198.51.106.0/24")
    relay, url = nostr_relay(lab, [net])
    hub = lab.node("hub", [net], ip="198.51.106.10")
    b = lab.node("b", [net], ip="198.51.106.20")
    env = f"MESHVPN_TEST_NOSTR_RELAYS={url}"
    hub.mv("init --name hub")
    # The company firewall: answers only, nothing new comes in.
    hub.sh("""
        iptables -A INPUT -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
        iptables -A INPUT -i lo -j ACCEPT
        iptables -A INPUT -p tcp --dport 7870 -j DROP
        iptables -A INPUT -p udp --dport 7870 -j DROP
    """)
    hub.up(env)
    b.mv(f"join {invite(hub)} --name b --endpoint 198.51.106.20:7870")
    b.up(env)
    wait(lambda: "announced as a new node" in (b.status().get("rendezvous") or ""),
         "b announced itself", timeout=90, interval=2)
    # Members look every 5 minutes.
    wait(lambda: hub.online("b") and b.online("hub"), "the hub connected out to b", timeout=420, interval=3)
    check("rendezvous: new node" in hub.log(), "found in the newcomers' place")
    check(ping(b, "hub.mesh", 3), "traffic between them")
    check("announced as a new node" not in (b.status().get("rendezvous") or ""), "status no longer says new node")


@test
def test_newcomer_finds_admin(lab):
    """A node joins with an invite whose address is out of date (the admin moved since), and
    nothing can reach the new node: it looks up the admin it knows from the invite through a
    Nostr relay and connects to its new address."""
    net = lab.network("pub", subnet="198.51.107.0/24")
    relay, url = nostr_relay(lab, [net])
    hub = lab.node("hub", [net], ip="198.51.107.10")
    b = lab.node("b", [net], ip="198.51.107.20")
    env = f"MESHVPN_TEST_NOSTR_RELAYS={url}"
    hub.mv("init --name hub")
    hub.up(env)
    inv = invite(hub, "--expires 1h")
    # The admin gets a new address from its provider before b uses the invite.
    hub.stop()
    run(["docker", "network", "disconnect", net, hub.c])
    run(["docker", "network", "connect", "--ip", "198.51.107.30", net, hub.c])
    hub.up(env)
    wait(lambda: "published 198.51.107.30:7870" in (hub.status().get("rendezvous") or ""),
         "hub's new entry at the relay", timeout=120, interval=2)
    # Nothing comes in to b.
    b.sh("""
        iptables -A INPUT -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
        iptables -A INPUT -i lo -j ACCEPT
        iptables -A INPUT -p tcp --dport 7870 -j DROP
        iptables -A INPUT -p udp --dport 7870 -j DROP
    """)
    b.mv(f"join {inv} --name b")
    b.up(env)
    wait(lambda: hub.online("b") and b.online("hub"), "b found the admin at its new address",
         timeout=240, interval=3)
    check("198.51.107.30" in (b.peer("hub") or {}).get("path", ""), f"path: {b.peer('hub')}")
    check(ping(b, "hub.mesh", 3), "traffic between them")


@test
def test_punch_ipv6(lab):
    """Two nodes behind stateful IPv6 firewalls (home router, mobile network), no node anyone can
    connect to, no port forward: they connect by hole punching over IPv6 (UDP and TCP)."""
    v4 = lab.network("v4")
    v6 = lab.network("v6", ipv6_only=True, subnet="2001:db8:78::/64")
    a, b = lab.node("a", [v4, v6]), lab.node("b", [v4, v6])
    for n in (a, b):
        # Like a home router's IPv6 firewall: only answers get in.
        n.sh("""
            ip6tables -A INPUT -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
            ip6tables -A INPUT -p ipv6-icmp -j ACCEPT
            ip6tables -A INPUT -i lo -j ACCEPT
            ip6tables -A INPUT -j DROP
        """)
    a.mv(f"init --name a --endpoint {a.c}:7870")
    a.up()
    b.mv(f"join {invite(a)} --name b")
    b.up()
    wait(lambda: a.online("b") and b.online("a"), "a and b connected over IPv4")
    # Their records name their IPv6 addresses; then IPv4 goes away for good.
    wait(lambda: "2001:db8:78:" in json.dumps((b.peer("a") or {})) or "2001:db8:78:" in b.mv("status"), "IPv6 known", 30)
    for n in (a, b):
        n.stop()
        run(["docker", "network", "disconnect", v4, n.c])
    a.up()
    b.up()
    wait(lambda: a.online("b") and b.online("a"), "a and b find each other again over IPv6", timeout=120, interval=2)
    wait(lambda: "hole punching: TCP link" in a.log() + b.log(), "a TCP link by hole punching", timeout=120, interval=2)
    path = (a.peer("b") or {}).get("path", "")
    check("2001:db8:78:" in path, f"path over IPv6: {path}")
    check(ping(a, b.ip(), 3) and ping(b, "a.mesh", 3), "traffic between them")
    # The link carries records: a rename on one side arrives on the other.
    a.mv("rename alpha")
    wait(lambda: b.peer("alpha") is not None, "the rename arrives over the punched link", 30)


@test
def test_join_punch(lab):
    """A new node joins although neither it nor the inviting node can be reached: they meet
    through the DHT (the invite's join slot) and hole punching over IPv6."""
    if not os.environ.get("MESHVPN_E2E_INTERNET"):
        print("  (skipped: uses the public BitTorrent DHT - set MESHVPN_E2E_INTERNET=1)")
        return
    # Separate IPv4 networks (Docker keeps them apart; each has internet for the DHT) and one
    # IPv6 network behind firewalls that only let answers in.
    na, nb = lab.network("a4"), lab.network("b4")
    v6 = lab.network("v6", ipv6_only=True, subnet="2001:db8:79::/64")
    a, b = lab.node("a", [na, v6]), lab.node("b", [nb, v6])
    for n in (a, b):
        n.sh("""
            ip6tables -A INPUT -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
            ip6tables -A INPUT -p ipv6-icmp -j ACCEPT
            ip6tables -A INPUT -i lo -j ACCEPT
            ip6tables -A INPUT -j DROP
        """)
    a.mv("init --name a")
    a.sh("sed -i 's/^dht = false$/dht = true/' /etc/meshvpn/config.toml")
    a.up()
    inv = invite(a)
    body = inv.strip().removeprefix("mesh1-")
    data = json.loads(base64.urlsafe_b64decode(body + "=" * (-len(body) % 4)))
    check(data.get("join") and data["join"]["v6"], f"the invite carries a join hint: {data.get('join')}")
    b.mv(f"join {inv} --name b")
    b.up()
    wait(lambda: a.online("b") and b.online("a"), "b joined", timeout=300, interval=3)
    check("joining: waiting for the inviting node" in b.log(), "b waited at the join slot")
    check("hole punching: TCP link" in a.log() + b.log(), "the link came from hole punching")
    check(ping(b, "a.mesh", 3), "traffic between them")


@test
def test_userspace(lab):
    """A container without NET_ADMIN/TUN: userspace mode, incoming TCP to local services, SOCKS and ssh out."""
    net = lab.network("net")
    hub = lab.node("hub", [net])
    box = lab.node("box", [net], caps=False)
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    box.mv(f"join {invite(hub)} --name box")
    box.up()
    wait(lambda: hub.online("box"), "box online")
    check(box.status().get("socks"), "box should run in userspace mode")
    box.sh("mkdir -p /srv && echo hello-box > /srv/index.html && (cd /srv && python3 -m http.server 8080 >/dev/null 2>&1 &)")
    hub.sh("mkdir -p /srv && echo hello-hub > /srv/index.html && (cd /srv && python3 -m http.server 8000 >/dev/null 2>&1 &)")
    time.sleep(1)
    check(ping(hub, "box.mesh"), "ping into userspace mode")
    check(wait(lambda: "hello-box" in hub.sh("curl -s -m5 http://box.mesh:8080/", ok=False).stdout, "http into the box", 20), "")
    p = hub.sh("curl -s -m5 http://box.mesh:9999/", ok=False)
    check(p.returncode == 7, f"closed port should be refused (curl 7), got {p.returncode}")
    # Services only for the box itself stay private, the SOCKS proxy included.
    box.sh("(cd /srv && python3 -m http.server 8081 --bind 127.0.0.1 >/dev/null 2>&1 &)")
    time.sleep(1)
    check("hello-box" in box.sh("curl -s -m5 http://127.0.0.1:8081/"), "loopback service runs")
    p = hub.sh("curl -s -m5 http://box.mesh:8081/", ok=False)
    check(p.returncode != 0 and "hello-box" not in p.stdout, "a 127.0.0.1-only service must not be reachable")
    p = hub.sh("curl -s -m5 -x socks5h://box.mesh:1055 http://hub.mesh:8000/", ok=False)
    check("hello-hub" not in p.stdout, "the box's SOCKS proxy must not be reachable from the mesh")
    out = hub.sh("for i in $(seq 10); do curl -s -m8 http://box.mesh:8080/ & done; wait", ok=False).stdout
    check(out.count("hello-box") == 10, f"parallel requests in: {out.count('hello-box')}/10")
    out = box.sh("curl -s -m5 -x socks5h://127.0.0.1:1055 http://hub.mesh:8000/")
    check("hello-hub" in out, "SOCKS out of the box")
    # A client that uses the same source port again later (they cycle through their ports) is a
    # new connection, not a retransmission to ignore.
    again = ("import socket,struct,sys\n"
             "s=socket.socket(); s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1)\n"
             "s.setsockopt(socket.SOL_SOCKET,socket.SO_LINGER,struct.pack('ii',1,0))\n"
             "s.settimeout(8); s.bind(('',40123)); s.connect(('box.mesh',8080))\n"
             "s.sendall(b'GET / HTTP/1.0\\r\\n\\r\\n'); d=b''\n"
             "while (c:=s.recv(4096)): d+=c\n"
             "print('hello-box' in d.decode()); s.close()\n")
    hub.sh(f"cat > /tmp/again.py <<'EOF'\n{again}EOF")
    check("True" in hub.sh("python3 /tmp/again.py", ok=False).stdout, "first connection from port 40123")
    time.sleep(32)
    check("True" in hub.sh("python3 /tmp/again.py", ok=False).stdout, "a later connection from the same port")
    # integrity both ways
    hub.sh("head -c 20000000 /dev/urandom > /tmp/d")
    want = hub.sh("sha256sum /tmp/d | cut -c1-16").strip()
    box.sh("(nc -l -p 5000 | sha256sum | cut -c1-16 > /tmp/in) &")
    time.sleep(1)
    hub.sh("nc -N box.mesh 5000 < /tmp/d")
    wait(lambda: box.sh("cat /tmp/in", ok=False).stdout.strip() == want, "20 MB intact into the box", 30)


@test
def test_ssh_host_key_probe(lab):
    """A hardened sshd (as on an NVIDIA DRIVE AGX): only an ECDSA host key, only ECDH over P-521
    and AES-256-GCM. The mesh's known_hosts has the key it really presents, so ssh with strict checking
    gets in."""
    net, (server, laptop) = mesh(lab, ["server", "laptop"])
    server.sh("ssh-keygen -A; printf 'HostKey /etc/ssh/ssh_host_ecdsa_key\\nKexAlgorithms ecdh-sha2-nistp521\\n"
              "Ciphers aes256-gcm@openssh.com\\n' > /etc/ssh/sshd_config.d/00-hostkey.conf; "
              "rm -f /usr/bin/ssh-keyscan; pkill -HUP -o -x sshd; true")
    server.stop()
    server.up()
    ecdsa = server.sh("cut -d' ' -f2 /etc/ssh/ssh_host_ecdsa_key.pub").strip()
    wait(lambda: ecdsa in laptop.sh("cat /var/lib/meshvpn/known_hosts", ok=False).stdout,
         "the laptop's known_hosts has the server's ECDSA key", 90)
    laptop.sh("useradd -m -s /bin/bash alice; su alice -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    server.sh("useradd -m -s /bin/bash bob")
    server.mv("ssh allow alice@laptop --as bob")
    wait(lambda: "alice@laptop" in server.mv("ssh-authorized-keys bob"), "server learns alice's key", 60)
    o = "-o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=5"
    p = laptop.sh(f"su alice -c 'ssh {o} bob@server.mesh whoami'", ok=False)
    check(p.stdout.strip() == "bob", f"strict host key checking should pass: {p.stderr}")


@test
def test_ssh_logins(lab):
    """Password-less SSH: per user, everyone, deny; keys only work from their node over the mesh."""
    net, (server, laptop) = mesh(lab, ["server", "laptop"])
    laptop.sh("useradd -m -s /bin/bash alice; useradd -m -s /bin/bash eve; "
              "for u in alice eve; do su $u -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'; done")
    server.sh("useradd -m -s /bin/bash bob")
    # An sshd that doesn't read sshd_config.d (RHEL 8 and its relatives): meshvpn adds the Include.
    server.sh("rm -f /etc/ssh/sshd_config.d/meshvpn.conf; sed -i '/^Include /d' /etc/ssh/sshd_config; pkill -HUP -o -x sshd; true")
    server.mv("ssh allow alice@laptop --as bob")
    head = server.sh("head -2 /etc/ssh/sshd_config")
    check("Include /etc/ssh/sshd_config.d/*.conf" in head, f"the Include should be at the top: {head}")
    wait(lambda: "alice@laptop" in server.mv("ssh-authorized-keys bob"), "server learns alice's key", 60)
    o = "-o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=5"
    login = lambda user, target: laptop.sh(f"su {user} -c 'ssh {o} {target} whoami'", ok=False).stdout.strip()  # noqa: E731
    check(login("alice", "bob@server.mesh") == "bob", "alice -> bob should work")
    check(login("eve", "bob@server.mesh") != "bob", "eve must not get in")
    check(login("alice", "root@server.mesh") != "root", "alice must not get root")
    check(login("alice", f"bob@{server.net_ip(net)}") != "bob", "the key must only work over the mesh")
    server.mv("ssh deny alice@laptop")
    check(login("alice", "bob@server.mesh") != "bob", "deny didn't take effect")
    server.mv("ssh allow everyone --as bob")
    check(login("eve", "bob@server.mesh") == "bob", "allow everyone didn't take effect")
    # A cluster account with a uid in the millions (LDAP, SSSD) is a person too: its key is published.
    laptop.sh("useradd -m -u 1065219 -s /bin/sh carol && su carol -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    server.mv("ssh allow carol@laptop --as bob")
    wait(lambda: "carol@laptop" in server.mv("ssh-authorized-keys bob"), "server learns carol's key (uid 1065219)", 90)
    check(login("carol", "bob@server.mesh") == "bob", "carol -> bob should work")


@test
def test_ssh_allow_key(lab):
    """ssh allow with a public key: through sshd and the built-in server, not depending on names; a shared name is refused."""
    net, (server, laptop, other) = mesh(lab, ["server", "laptop", "other"])
    box = lab.node("box", [net], caps=False, cmd=["sleep", "infinity"])  # no sshd: the built-in server
    box.mv(f"join {invite(server)} --name box")
    pair = lambda n, u, f: n.sh(f"su {u} -c 'ssh-keygen -q -t ed25519 -N \"\" -C {u}@device -f ~/{f}; cat ~/{f}.pub'").strip()  # noqa: E731
    server.sh("useradd -m -s /bin/bash bob")
    laptop.sh("useradd -m -s /bin/bash alice; useradd -m -s /bin/bash eve")
    # Not ~/.ssh/id_*: published by no node, so only this rule can let them in.
    alice = pair(laptop, "alice", "secret")
    pair(laptop, "eve", "secret")
    o = "-o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=5 -o IdentitiesOnly=yes -i ~/secret"
    login = lambda n, user, target: n.sh(f"su {user} -c 'ssh {o} {target} whoami'", ok=False).stdout.strip()  # noqa: E731
    check(login(laptop, "alice", "bob@server.mesh") != "bob", "no rule yet")

    # The way a .pub file is pasted: unquoted, with its comment.
    p = server.mv(f"ssh allow {alice} --as bob")
    check("this key may log in here as bob" in p, p)
    check("meshvpn:key:alice@device" in server.mv("ssh-authorized-keys bob"), "no authorized_keys line")
    check("alice@device" in server.mv("ssh list"), "ssh list should show the key")
    check(login(laptop, "alice", "bob@server.mesh") == "bob", "the key should get in through sshd")
    check(login(laptop, "eve", "bob@server.mesh") != "bob", "another key must not get in")
    check(login(laptop, "alice", "root@server.mesh") != "root", "only the account named")
    check(login(laptop, "alice", f"bob@{server.net_ip(net)}") != "bob", "only over the mesh")
    # From another device with the same key: the rule is the key, not the device.
    other.sh("useradd -m -s /bin/bash carol")
    run(["docker", "cp", f"{laptop.c}:/home/alice/secret", "/tmp/mv-e2e-secret"])
    try:
        run(["docker", "cp", "/tmp/mv-e2e-secret", f"{other.c}:/home/carol/secret"])
    finally:
        os.remove("/tmp/mv-e2e-secret")
    other.sh("chown carol /home/carol/secret; chmod 600 /home/carol/secret")
    check(login(other, "carol", "bob@server.mesh") == "bob", "the key from another node")

    # Nothing but a plain key gets into authorized_keys.
    p = server.mv(f"ssh allow 'command=\"id\" {alice}' --as bob", ok=False)
    check(p.returncode != 0, f"a key with options was accepted: {p.stdout}")
    p = server.mv("ssh allow ssh-ed25519 AAAAbroken --as bob", ok=False)
    check(p.returncode != 0 and "not one SSH public key" in p.stderr, f"a broken key: {p.stderr}")
    check("command=" not in server.mv("ssh-authorized-keys bob"), "options reached authorized_keys")

    server.mv(f"ssh deny {alice}")
    check(login(laptop, "alice", "bob@server.mesh") != "bob", "deny didn't take effect")

    # The built-in server; set before meshvpn ever ran, so the rule comes from the config.
    check("takes effect" in box.mv(f"ssh allow {alice} --as agent"), "ssh allow before the first start")
    box.up()
    wait(lambda: box.status().get("ssh_server") == "built-in", "built-in ssh server active")
    wait(lambda: laptop.online("box"), "box online at laptop")
    check(wait(lambda: login(laptop, "alice", "agent@box.mesh") == "agent" or None, "key through the built-in server", 60),
          "the key should get in through the built-in server")
    check(login(laptop, "eve", "agent@box.mesh") != "agent", "another key must not get in the built-in server")

    # A second device calling itself laptop: no guessing which one is meant.
    twin = lab.node("twin", [net])
    twin.mv(f"join {invite(server)} --name laptop")
    twin.up()
    wait(lambda: len([p for p in server.status()["peers"] if p["name"].startswith("laptop")]) == 2, "server sees both", 60)
    p = server.mv("ssh allow laptop --as bob", ok=False)
    check(p.returncode != 0 and "nodes match" in p.stderr, f"a shared name should be refused: {p.stdout}{p.stderr}")
    check("-> bob" not in server.mv("ssh list"), "no rule should be left behind")
    ident = [p for p in server.status()["peers"] if p["name"].startswith("laptop")][0]["id"]
    check("may now log in" in server.mv(f"ssh allow {ident} --as bob"), "by id should work")


@test
def test_ssh_authorized_keys(lab):
    """The built-in server takes keys from the account's authorized_keys, as sshd would, and only what it can honour."""
    net = lab.network("net")
    hub = lab.node("hub", [net])
    box = lab.node("box", [net], caps=False, cmd=["sleep", "infinity"])  # no sshd: the built-in server
    off = lab.node("off", [net], caps=False, cmd=["sleep", "infinity"])
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    box.mv(f"join {invite(hub)} --name box")
    off.mv(f"join {invite(hub)} --name off")
    off.sh("sed -i 's/^ssh_authorized_keys = true/ssh_authorized_keys = false/' /etc/meshvpn/config.toml")
    for n in (box, off):
        n.up()
        wait(lambda n=n: n.status().get("ssh_server") == "built-in", f"{n.name}: built-in ssh server active")
        wait(lambda n=n: hub.online(n.name), f"{n.name} online")
    # Not id_*: published by no node, so no meshvpn rule can be what lets it in.
    pub = hub.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -C other-service -f ~/secret; cat ~/secret.pub'").strip()
    o = "-o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=5 -o IdentitiesOnly=yes -i ~/secret"
    login = lambda n: hub.sh(f"su agent -c 'ssh {o} agent@{n}.mesh whoami'", ok=False).stdout.strip()  # noqa: E731
    put = lambda n, line: n.sh(  # noqa: E731
        f"mkdir -p /home/agent/.ssh; cat > /home/agent/.ssh/authorized_keys <<'EOT'\n{line}\nEOT\n"
        "chown -R agent /home/agent/.ssh; chmod 700 /home/agent/.ssh; chmod 600 /home/agent/.ssh/authorized_keys")
    check(login("box") != "agent", "no key yet")
    put(box, pub)
    check(login("box") == "agent", "a key in authorized_keys should get in")
    # Options can't be honoured here: refused, not given more than they were meant to have.
    put(box, f'command="/bin/false" {pub}')
    check(login("box") != "agent", "a key limited by options must not get a shell")
    check("only sshd can apply" in box.mv("ssh list") + box.mv("doctor", ok=False).stdout, "should say why")
    # Writable by others: anyone could add themselves.
    put(box, pub)
    box.sh("chmod 666 /home/agent/.ssh/authorized_keys")
    check(login("box") != "agent", "a file others can write to must not count")
    box.sh("chmod 600 /home/agent/.ssh/authorized_keys")
    box.sh("chmod 777 /home/agent/.ssh")
    check(login("box") != "agent", "a directory others can write to must not count")
    box.sh("chmod 700 /home/agent/.ssh")
    check(login("box") == "agent", "back to normal")
    # Every account by its own file.
    box.sh("useradd -m -s /bin/bash victim; mkdir -p /home/victim/.ssh; "
           f"echo '{pub}' > /home/victim/.ssh/authorized_keys; chown -R victim /home/victim/.ssh; "
           "chmod 700 /home/victim/.ssh; chmod 755 /home/victim")
    check(hub.sh(f"su agent -c 'ssh {o} victim@box.mesh whoami'", ok=False).stdout.strip() == "victim",
          "each account uses its own file")
    box.sh("rm /home/victim/.ssh/authorized_keys")
    check(hub.sh(f"su agent -c 'ssh {o} victim@box.mesh whoami'", ok=False).stdout.strip() != "victim",
          "removed from the file: out")
    put(off, pub)
    check(login("off") != "agent", "ssh_authorized_keys = false turns it off")


@test
def test_net_why(lab):
    """net why: nothing wrong on a direct path; tells one-way from no way, from both ends."""
    pub = lab.network("pub", subnet="198.51.102.0/24")
    nets = {x: lab.network(f"lan{x}", internal=True) for x in "AB"}
    hub = lab.node("hub", [pub], ip="198.51.102.10")
    routers, clients = {}, {}
    for x in "AB":
        r = lab.node(f"nat{x}", [pub, nets[x]], caps=False, net_admin=True,
                     sysctls=["net.ipv4.ip_forward=1"], install=False)
        out_if = r.sh("ip -o -4 addr | awk '/198.51.102/ {print $2}'").strip()
        pub_ip = r.net_ip(pub)
        r.sh(f"""
            iptables -t nat -A POSTROUTING -o {out_if} -p udp --sport 7870 -j SNAT --to-source {pub_ip}:7870
            iptables -t nat -A POSTROUTING -o {out_if} -j MASQUERADE
            iptables -A INPUT -i {out_if} -m conntrack --ctstate NEW,INVALID -j DROP
        """)
        routers[x] = r
        c = lab.node(f"client{x.lower()}", [nets[x]])
        c.sh(f"ip route add default via {r.net_ip(nets[x])}")
        clients[x] = c
    hub.mv("init --name hub --endpoint 198.51.102.10:7870")
    hub.up()
    for c in clients.values():
        c.mv(f"join {invite(hub)} --name {c.name}")
        c.up()
    a, b = clients["A"], clients["B"]
    wait(lambda: a.online("clientb"), "clients see each other", timeout=60)
    wait(lambda: "UDP" in (a.peer("clientb") or {}).get("path", ""), "direct UDP path", timeout=90)

    # Nothing to find out.
    r = a.mvj("net why clientb", timeout=30)
    check(r["verdict"] == "direct-udp" and r["direct"], f"direct: {r}")
    check("nothing is wrong" in a.mv("net why clientb", timeout=30), "should say so")

    # Only B's packets are dropped, on the way into A's network: A's still reach B.
    b_pub = routers["B"].net_ip(pub)
    routers["A"].sh(f"iptables -I FORWARD -p udp -s {b_pub} -j DROP")
    wait(lambda: "UDP" not in (a.peer("clientb") or {}).get("path", ""), "A loses the path", timeout=60)
    wait(lambda: "UDP" not in (b.peer("clienta") or {}).get("path", ""), "B loses the path", timeout=60)
    p = a.mv("net why clientb --json", ok=False, timeout=30)
    r = json.loads(p.stdout)
    check(p.returncode == 1, "no direct connection: exit code 1")
    check(r["verdict"] == "one-way", f"one-way: {r}")
    check(r["there"] and r["there"]["heard"] > 0 and r["here"]["heard"] == 0, f"who heard whom: {r}")
    check(r["here"]["sent"] > 0 and r["there"]["sent"] > 0, f"both sides test: {r}")
    check("clienta's probes reach clientb" in r["why"], r["why"])

    # Now nothing gets through. Either side can ask.
    routers["A"].sh(f"iptables -I FORWARD -p udp -d {b_pub} -j DROP")
    p = b.mv("net why clienta --json", ok=False, timeout=30)
    r = json.loads(p.stdout)
    check(r["verdict"] == "firewall" and r["here"]["heard"] == 0 and r["there"]["heard"] == 0, f"no way: {r}")
    p = b.mv("net why clienta", ok=False, timeout=30)
    check(p.returncode == 1 and "Why:" in p.stdout and "tcpdump" in p.stdout and "relay" in p.stdout, f"says: {p.stdout}")

    # Unblocked, the test brings the path back at once: both sides probe together.
    routers["A"].sh(f"iptables -D FORWARD -p udp -d {b_pub} -j DROP; iptables -D FORWARD -p udp -s {b_pub} -j DROP")
    routers["A"].sh("conntrack -F 2>/dev/null; true")
    r = json.loads(a.mv("net why clientb --json", ok=False, timeout=30).stdout)
    check(r["verdict"] in ("direct-udp", "unstable"), f"after unblocking: {r}")

    # What can't be tested.
    p = a.mv("net why nosuchnode", ok=False, timeout=30)
    check(p.returncode != 0 and "no node named" in p.stderr, p.stderr)
    p = a.mv("net why clienta", ok=False, timeout=30)
    check(p.returncode != 0 and "this machine" in p.stderr, p.stderr)


@test
def test_exec_cp(lab):
    """exec on tags with exit codes; cp up and down with intact data."""
    net, (ctl, g1, g2) = mesh(lab, ["ctl", "g1", "g2"], tags="gpu", join_args="--ssh-allow-all agent")
    ctl.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    for g in (g1, g2):
        wait(lambda g=g: "agent@ctl" in g.mv("ssh-authorized-keys agent"), f"{g.name} learns ctl's key", 60)
    r = ctl.mvj("exec tag:gpu -- hostname", user="agent")
    check(r["ok"] and sorted(x["stdout"].strip() for x in r["results"]) == ["g1", "g2"], f"exec: {r}")
    p = ctl.mv("exec all -- false", user="agent", ok=False)
    check(p.returncode == 1, "a failing node should give exit code 1")
    p = ctl.mv("exec g1 --timeout 2 -- sleep 10", user="agent", ok=False)
    check("timeout" in p.stderr + p.stdout, "timeout not reported")
    ctl.sh("mkdir -p proj/src && echo 'print(1)' > proj/src/t.py && head -c 3000000 /dev/urandom > proj/w.bin", user="agent")
    ctl.mv("cp ./proj tag:gpu:/home/agent/runs/", user="agent")
    want = sha(ctl, "proj", user="agent")
    for g in (g1, g2):
        check(sha(g, "/home/agent/runs/proj") == want, f"upload to {g.name} corrupted")
    # `node:~` is the home directory there (not a directory named `~`), both directions.
    ctl.mv("cp ./proj/src/t.py g1:~", user="agent")
    ctl.mv("cp ./proj/src g1:~/tilde/", user="agent")
    check(g1.sh("cat /home/agent/t.py /home/agent/tilde/src/t.py") == "print(1)\nprint(1)\n"
          and g1.sh("test -e '/home/agent/~' && echo bad || echo ok").strip() == "ok", "cp to node:~")
    ctl.mv("cp g1:~/tilde ./fromhome", user="agent")
    check(ctl.sh("cat fromhome/tilde/src/t.py", user="agent") == "print(1)\n", "cp from node:~/...")
    ctl.mv("exec tag:gpu -- 'hostname > runs/proj/host.txt'", user="agent")
    ctl.mv("cp tag:gpu:/home/agent/runs/proj/host.txt ./out", user="agent")
    for g in ("g1", "g2"):
        check(ctl.sh(f"cat out/{g}/host.txt", user="agent").strip() == g, f"download from {g}")
    # On a terminal: a progress bar and a summary on stderr; without one (above) none.
    ctl.sh("head -c 60000000 /dev/urandom > big.bin", user="agent")
    out = ctl.sh("script -qec 'meshvpn cp ./big.bin tag:gpu:/home/agent/big/' /dev/null", user="agent")
    check("to 2 nodes: 120.0 MB in" in out and "copied on 2/2" in out, f"progress on a terminal: {out[-600:]!r}")
    out = ctl.sh("script -qec 'meshvpn cp g1:/home/agent/big/big.bin ./back' /dev/null", user="agent")
    check("from g1: 60.0 MB in" in out, f"download progress: {out[-600:]!r}")
    sums = ctl.sh("sha256sum < back/big.bin; sha256sum < big.bin", user="agent").split("\n")
    check(sums[0] == sums[1], "download with progress corrupted")
    p = ctl.mv("cp ./big.bin g2:/home/agent/big2/", user="agent", ok=False)
    check(p.returncode == 0 and "\r" not in p.stderr and "MB in" not in p.stderr, f"progress without a terminal: {p.stderr!r}")
    # Breaks: the connection lost mid-file (ssh killed) is picked up again by itself; the whole
    # command killed leaves a partial file that the same command continues; finished files are
    # skipped. Both directions.
    ctl.sh("head -c 800000000 /dev/urandom > huge.bin && mkdir -p tree/sub && echo a > tree/sub/a.txt "
           "&& cp huge.bin tree/sub/", user="agent")
    want = ctl.sh("sha256sum < huge.bin", user="agent")
    out = ctl.sh("meshvpn cp ./huge.bin g1:/home/agent/r/ 2>&1 & sleep 1.5; pkill -x ssh; wait", user="agent")
    check("connection lost" in out and "copied on 1/1" in out, f"no reconnect: {out[-600:]!r}")
    check(g1.sh("sha256sum < /home/agent/r/huge.bin") == want, "upload after a reconnect corrupted")
    ctl.sh("timeout -s KILL 1.5 meshvpn cp ./tree g2:/home/agent/r/ || true; pkill -x ssh || true", user="agent")
    part = g2.sh("ls -a /home/agent/r/tree/sub/ 2>/dev/null || true")
    check(".meshvpn-part" in part, f"no partial file after a killed copy: {part!r}")
    ctl.mv("cp ./tree g2:/home/agent/r/", user="agent")
    check(g2.sh("sha256sum < /home/agent/r/tree/sub/huge.bin") == want, "continued upload corrupted")
    check(".meshvpn-part" not in g2.sh("ls -a /home/agent/r/tree/sub/"), "partial file left behind")
    out = ctl.sh("script -qec 'meshvpn cp ./tree g2:/home/agent/r/' /dev/null", user="agent")
    check(" MB in" not in out and "800.0 MB was there already" in out and "copied on 1/1" in out,
          f"finished files sent again: {out[-400:]!r}")
    ctl.sh("timeout -s KILL 1.5 meshvpn cp g2:/home/agent/r/tree ./down || true; pkill -x ssh || true", user="agent")
    out = ctl.sh("meshvpn cp g2:/home/agent/r/tree ./down 2>&1 & sleep 1; pkill -x ssh; wait", user="agent")
    check("copied on 1/1" in out, f"download after breaks: {out[-600:]!r}")
    check(ctl.sh("sha256sum < down/tree/sub/huge.bin; cat down/tree/sub/a.txt", user="agent") == want + "a\n",
          "continued download corrupted")


@test
def test_exec_password(lab):
    """No SSH key login: exec and cp ask for the password once on a terminal (one that doesn't
    work on a node: ssh asks for that node's own); without a terminal nothing waits."""
    net, (ctl, g1, g2) = mesh(lab, ["ctl", "g1", "g2"], tags="gpu")
    for g in (g1, g2):
        g.sh("echo agent:sekret-1 | chpasswd")
    p = ctl.mv("exec g1 -- true", user="agent", ok=False)
    check(p.returncode == 1 and "Permission denied" in p.stdout + p.stderr, f"without a terminal: {p.stdout}{p.stderr}")
    out = ctl.sh("(sleep 4; printf 'sekret-1\\n') | script -qec 'meshvpn exec tag:gpu -- hostname' /dev/null", user="agent")
    check(out.count("Password (used for ") == 1, f"asked once: {out!r}")
    check("sekret" not in out, f"the password was shown: {out!r}")
    check("── g1 (ok" in out and "── g2 (ok" in out, f"exec with a password: {out!r}")
    check(not ctl.sh("pgrep -x ssh || true").strip(), "ssh connections left behind")
    ctl.sh("mkdir -p d && head -c 3000000 /dev/urandom > d/w.bin", user="agent")
    out = ctl.sh("(sleep 4; printf 'sekret-1\\n') | script -qec 'meshvpn cp ./d tag:gpu:/home/agent/r/' /dev/null", user="agent")
    want = sha(ctl, "d", user="agent")
    for g in (g1, g2):
        check(sha(g, "/home/agent/r/d") == want, f"cp with a password to {g.name}: {out[-400:]!r}")
    # launch --detach: the launcher has no terminal - it gets the connections made before.
    ctl.sh("(sleep 4; printf 'sekret-1\\n') | script -qec 'meshvpn launch tag:gpu --detach -- sleep 3' /dev/null", user="agent")
    wait(lambda: ctl.mvj("jobs list", user="agent")[0]["state"] != "running", "detached job ends", 60)
    job = ctl.mvj("jobs list", user="agent")[0]
    check(job["state"] == "succeeded", f"detached job with a password: {job}")
    # Another password on g2: ssh asks for that one.
    g2.sh("echo agent:sekret-2 | chpasswd")
    # ssh drops what was typed before its prompt: the second password again until it is asked.
    out = ctl.sh("(sleep 4; printf 'sekret-1\\n'; for i in 1 2 3 4 5 6 7 8; do sleep 3; printf 'sekret-2\\n'; done) | "
                 "script -qec 'meshvpn exec tag:gpu -- hostname' /dev/null", user="agent")
    check("doesn't work for agent@g2" in out and "── g1 (ok" in out and "── g2 (ok" in out, f"g2's own password: {out!r}")
    check(not ctl.sh("pgrep -x ssh || true").strip(), "ssh connections left behind")


@test
def test_launch(lab):
    """Distributed launch: rendezvous, failure stops the others, jobs stop / kill -9 leave nothing behind."""
    net, (ctl, g1, g2) = mesh(lab, ["ctl", "g1", "g2"], tags="gpu", join_args="--ssh-allow-all agent")
    ctl.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    for g in (g1, g2):
        wait(lambda g=g: "agent@ctl" in g.mv("ssh-authorized-keys agent"), f"{g.name} learns ctl's key", 60)
    time.sleep(22)  # first LAN check
    out = ctl.mv("launch tag:gpu -- torchrun train.py", user="agent", timeout=120)
    check("rendezvous complete: rank1" in out, f"no rendezvous:\n{out}")
    check("ifname=eth0" in out, "nodes on one LAN should use it")
    # The check before training: fine here, and it finds a firewall instead of a hang later.
    r = ctl.mvj("net check tag:gpu --mb 8", user="agent", timeout=180)
    check(r["ok"] and r["path"] == "lan" and r["slowest_mbps"] > 1, f"net check: {r}")
    check({e["NCCL_SOCKET_IFNAME"] for e in r["env"].values()} == {"eth0"}, f"net check env: {r['env']}")
    check(len(r["pairs"]) == 3, f"both directions and the master's port: {r['pairs']}")
    out = ctl.mv("net check tag:gpu --mb 8", user="agent", timeout=180)
    check("NCCL's TCP connections will work" in out and "slowest:" in out, f"net check says: {out}")
    g2.sh("iptables -I INPUT -p tcp --dport 40000:60000 -j DROP")
    p = ctl.mv("net check tag:gpu --mb 8", user="agent", ok=False, timeout=180)
    check(p.returncode == 1 and "problem:" in p.stdout and "a firewall on g2" in p.stdout, f"a firewall: {p.stdout}{p.stderr}")
    g2.sh("iptables -D INPUT -p tcp --dport 40000:60000 -j DROP")
    # The torchrun stand-in is a python3 script: count it by its command line.
    leftover = lambda: sum(  # noqa: E731
        int(g.sh("pgrep -fc '^python3 /usr/local/bin/torchrun' || true").strip() or 0) for g in (g1, g2)
    )
    p = ctl.mv("launch tag:gpu -- env FAIL_RANK=1 STEPS=30 torchrun t.py", user="agent", ok=False, timeout=120)
    check(p.returncode == 1 and "stopping the other nodes" in p.stderr, f"failure handling:\n{p.stderr}")
    wait(lambda: leftover() == 0, "no processes left after a failure", 20)
    job = ctl.mvj("launch tag:gpu --detach -- env STEPS=300 torchrun t.py", user="agent")
    wait(lambda: leftover() == 2, "detached job running", 20)
    ctl.mv(f"jobs stop {job['id']}", user="agent", timeout=40)
    wait(lambda: leftover() == 0, "jobs stop leaves nothing", 20)
    job = ctl.mvj("launch tag:gpu --detach -- env STEPS=300 torchrun t.py", user="agent")
    wait(lambda: leftover() == 2, "detached job running", 20)
    ctl.sh(f"kill -9 {job['pid']}")
    wait(lambda: leftover() == 0, "kill -9 of the launcher leaves nothing", 30)
    jobs = ctl.mvj("jobs list", user="agent")
    check(jobs[0]["id"] == job["id"], f"newest job first: {[j['id'] for j in jobs]}")
    check(jobs[0]["state"] == "lost", f"job should be 'lost': {jobs[0]}")


@test
def test_gpu_reservations(lab):
    """Reservations: race, all-or-nothing, expiry, launch --gpus."""
    net = lab.network("net")
    ctl, g1, g2 = (lab.node(n, [net]) for n in ("ctl", "g1", "g2"))
    g1.fake_gpus([("NVIDIA H100", 81559, 400, 0)] * 2)
    g2.fake_gpus([("NVIDIA A100", 81920, 500, 0), ("NVIDIA A100", 81920, 70000, 99), ("NVIDIA A100", 81920, 500, 0)])
    ctl.mv(f"init --name ctl --endpoint {ctl.c}:7870")
    ctl.up()
    for g in (g1, g2):
        g.mv(f"join {invite(ctl)} --name {g.name} --tag gpu --ssh-allow-all agent")
        g.up()
        wait(lambda g=g: ctl.online(g.name), f"{g.name} online")
    ctl.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    for g in (g1, g2):
        wait(lambda g=g: "agent@ctl" in g.mv("ssh-authorized-keys agent"), f"{g.name} learns ctl's key", 60)
    rows = ctl.mvj("gpu list", user="agent")
    check([r["state"] for r in rows if r["node"] == "g2"] == ["free", "busy", "free"], f"gpu states: {rows}")
    ctl.mv("gpu reserve g1 -n 1", user="agent")
    p = [threading.Thread(target=lambda: ctl.mv("gpu reserve g1 -n 1", user="agent", ok=False)) for _ in range(2)]
    [t.start() for t in p]
    [t.join() for t in p]
    reserved = lambda: [r for r in ctl.mvj("gpu list", user="agent") if r["state"] == "reserved"]  # noqa: E731
    wait(lambda: len(reserved()) == 2, "exactly one racer got the last GPU on g1", 20)
    p = ctl.mv("gpu reserve g1 g2 -n 1", user="agent", ok=False)
    check(p.returncode != 0, "g1 is full: must fail")
    time.sleep(2)
    check(not any(r["node"] == "g2" for r in reserved()), "all or nothing: g2 must not stay reserved")
    ids = sorted({r["reservation"]["id"] for r in reserved()})
    ctl.mv(f"gpu release {' '.join(ids)}", user="agent")
    wait(lambda: not reserved(), "released", 20)
    ctl.mv("gpu reserve g2 -n 1 --for 3s", user="agent")
    wait(lambda: not reserved(), "expired by itself", 30)
    out = ctl.mv("launch tag:gpu --gpus 2 -- torchrun t.py", user="agent", timeout=120)
    check("cuda=0,2" in out and "cuda=0,1" in out and "nproc=2" in out, f"launch --gpus env:\n{out}")
    wait(lambda: not reserved(), "launch releases its GPUs", 20)
    p = ctl.mv("launch tag:gpu --gpus 3 -- torchrun t.py", user="agent", ok=False)
    check(p.returncode != 0 and "rank" not in p.stdout, "must not start without enough GPUs")


@test
def test_gpu_two_networks(lab):
    """A machine in two networks: a GPU reserved in one is taken in the other too (and shown there without its holder)."""
    net_a, net_b = lab.network("a"), lab.network("b")
    hub_a, hub_b = lab.node("huba", [net_a]), lab.node("hubb", [net_b])
    box = lab.node("box", [net_a, net_b], caps=False)
    box.fake_gpus([("NVIDIA A100", 40960, 300, 0)] * 2)
    hub_a.mv(f"init --name huba --endpoint {hub_a.c}:7870")
    hub_a.up()
    hub_b.mv(f"init --name hubb --network lab --endpoint {hub_b.c}:7870")
    hub_b.up()
    box.mv(f"join {invite(hub_a)} --name box", user="agent")
    box.mv(f"join {invite(hub_b)} --name box", user="agent")
    box.mv("install", user="agent", timeout=60)
    wait(lambda: hub_a.online("box") and hub_b.online("box"), "box online in both", 60)

    def reserve(net, args):
        return box.mv(f"{net} gpu reserve-local {args} --ttl-ms 600000 --holder test", user="agent", ok=False)

    p = reserve("", "--gpus 0")
    check(p.returncode == 0 and '"gpus":[0]' in p.stdout.replace(" ", ""), f"GPU 0 in the first network: {p.stdout}{p.stderr}")
    lease = json.loads(p.stdout)
    p = reserve("--net lab", "--gpus 0")
    check(p.returncode != 0 and "another network" in p.stdout + p.stderr, f"GPU 0 is taken in the other network: {p.stdout}{p.stderr}")
    p = reserve("--net lab", "--count 2")
    check(p.returncode != 0, f"only one GPU is left: {p.stdout}{p.stderr}")
    p = reserve("--net lab", "--count 1")
    check(p.returncode == 0 and '"gpus":[1]' in p.stdout.replace(" ", ""), f"GPU 1 in the second: {p.stdout}{p.stderr}")
    # The other network's nodes see GPU 0 as reserved, without who has it.
    def leases(hub, name):
        return (hub.peer(name) or {}).get("leases", [])
    wait(lambda: any(l["gpus"] == [0] and "another network" in l["holder"] for l in leases(hub_b, "box")),
         "hubb sees GPU 0 reserved in another network", 40)
    check(not any("test" == l["holder"] and l["gpus"] == [0] for l in leases(hub_b, "box")), "no holder from the other network")
    p = box.mv(f"--net lab gpu release-local {lease['id']}", user="agent", ok=False)
    check(p.returncode != 0 and "another network" in p.stdout + p.stderr, f"released only where it was made: {p.stdout}{p.stderr}")
    box.mv(f"gpu release-local {lease['id']}", user="agent")
    p = reserve("--net lab", "--gpus 0")
    check(p.returncode == 0, f"GPU 0 free again in the other network: {p.stdout}{p.stderr}")
    wait(lambda: any(l["gpus"] == [1] and "another network" in l["holder"] for l in leases(hub_a, "box")),
         "huba sees the second network's GPU 1", 40)


@test
def test_connect_outside(lab):
    """A node on the internet joins a firewalled network: the network connects to it (meshvpn connect)."""
    corp = lab.network("corp", internal=True)
    pub = lab.network("pub")
    hub = lab.node("hub", [corp, pub])  # inside, but may connect out
    a = lab.node("a", [corp])
    edge = lab.node("edge", [pub])
    edge_ip = edge.net_ip(pub)
    # The firewall: nothing from the internet gets into the hub, answers to its own connections do.
    hub.sh(f"iptables -A INPUT -s {edge_ip} -m conntrack --ctstate NEW -j DROP")
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    a.mv(f"join {invite(hub)} --name a")
    a.up()
    wait(lambda: hub.online("a"), "a online")
    edge.mv(f"join {invite(hub)} --name edge --endpoint {edge_ip}:7870")
    edge.up()
    wait(lambda: any("meshvpn connect" in w for w in edge.status().get("warnings", [])),
         "edge says how to connect it", 60)
    check(not hub.online("edge"), "edge should not get in by itself")
    hub.mv(f"connect {edge_ip}")
    wait(lambda: hub.online("edge") and edge.online("hub"), "edge admitted and linked", 60)
    wait(lambda: a.online("edge") and edge.online("a"), "a and edge learn about each other", 60)
    check(ping(a, "edge.mesh") and ping(edge, "a.mesh"), "a <-> edge through the hub")
    check(not any("meshvpn connect" in w for w in edge.status().get("warnings", [])), "warning should be gone")


@test
def test_exit_node(lab):
    """Exit nodes: internet through another node (kernel and userspace clients), never into its LAN."""
    net = lab.network("net", internal=True)  # the clients' network: no internet
    inet = lab.network("inet", subnet="11.11.11.0/24")  # stands in for the internet
    lan = lab.network("lan", internal=True)  # the exit's own LAN
    gw = lab.node("gw", [net, inet, lan], sysctls=["net.ipv4.ip_forward=1"])
    client = lab.node("client", [net])
    box = lab.node("box", [net], caps=False)
    web = lab.node("web", [inet], install=False)
    printer = lab.node("printer", [lan], install=False)
    for n in (web, printer):
        n.sh(f"mkdir -p /srv && echo hello-{n.name} > /srv/index.html && "
             "(cd /srv && python3 -m http.server 8000 >/tmp/http.log 2>&1 &)")
    web_ip, printer_ip, gw_inet = web.net_ip(inet), printer.net_ip(lan), gw.net_ip(inet)
    gw.mv(f"init --name gw --endpoint {gw.c}:7870")
    gw.up()
    for n in (client, box):
        n.mv(f"join {invite(gw)} --name {n.name}")
        n.up()
        wait(lambda n=n: gw.online(n.name), f"{n.name} online")
    get = lambda n, url, proxy="": n.sh(f"curl -s -m5 {proxy} {url}", ok=False).stdout  # noqa: E731
    check("hello-web" not in get(client, f"http://{web_ip}:8000/"), "client should have no internet yet")
    p = client.mv("exit use gw", ok=False)
    check(p.returncode != 0 and "exit offer" in p.stdout + p.stderr, f"gw doesn't offer yet: {p.stdout}{p.stderr}")
    gw.mv("exit offer")
    wait(lambda: any(e["name"] == "gw" for e in client.mvj("exit list")["exits"]), "client sees the exit", 30)
    client.mv("exit use gw")
    check("gw" in (client.status().get("exit_via") or ""), "status shows the exit")
    check("hello-web" in get(client, f"http://{web_ip}:8000/"), "internet through the exit")
    check(gw_inet in web.sh("cat /tmp/http.log"), "the web server should see the exit's address")
    check("hello-printer" not in get(client, f"http://{printer_ip}:8000/"), "the exit's LAN must stay closed")
    # The exit host itself: by its mesh address, never by its other ones (past the extension's filter).
    gw.sh("mkdir -p /srv && echo hello-gw > /srv/index.html && (cd /srv && python3 -m http.server 8001 >/tmp/gw-http.log 2>&1 &)")
    wait(lambda: "hello-gw" in get(client, "http://gw.mesh:8001/"), "the exit host by its mesh address", 20)
    check("hello-gw" not in get(client, f"http://{gw_inet}:8001/"), "the exit host's public address through the exit")
    check(ping(client, "gw.mesh") and ping(gw, "client.mesh"), "the mesh keeps working")
    # userspace client: through the SOCKS proxy
    box.mv("exit use gw")
    check("hello-web" in get(box, f"http://{web_ip}:8000/", "-x socks5h://127.0.0.1:1055"), "SOCKS through the exit")
    check("hello-printer" not in get(box, f"http://{printer_ip}:8000/", "-x socks5h://127.0.0.1:1055"),
          "the exit's LAN must stay closed to SOCKS too")
    # off again, and nothing left behind
    client.mv("exit off")
    check("hello-web" not in get(client, f"http://{web_ip}:8000/"), "exit off should end it")
    check("7869" not in client.sh("ip rule"), "routing rules left behind")
    client.mv("exit use gw")
    client.stop()
    check("7869" not in client.sh("ip rule") and "meshvpn-exit" not in client.sh("iptables-save"),
          "stopping meshvpn should clean up")
    gw.mv("exit offer --stop")
    check("meshvpn-exit" not in gw.sh("iptables-save"), "exit rules left behind")


@test
def test_lan_devices(lab):
    """LAN devices: a device without meshvpn reached by name through a node in its LAN, and only that one."""
    net = lab.network("net", internal=True)
    lan = lab.network("lan", internal=True, subnet="192.168.77.0/24")
    gw = lab.node("gw", [net, lan], sysctls=["net.ipv4.ip_forward=1"])
    client = lab.node("client", [net])
    box = lab.node("box", [net], caps=False)
    nas = lab.node("nas", [lan], install=False)
    printer = lab.node("printer", [lan], install=False)
    for n in (nas, printer):
        n.sh(f"mkdir -p /srv && echo hello-{n.name} > /srv/index.html && "
             "(cd /srv && python3 -m http.server 8000 >/tmp/http.log 2>&1 &)")
    nas_ip, printer_ip, gw_lan = nas.net_ip(lan), printer.net_ip(lan), gw.net_ip(lan)
    gw.mv(f"init --name gw --endpoint {gw.c}:7870")
    gw.up()
    for n in (client, box):
        n.mv(f"join {invite(gw)} --name {n.name}")
        n.up()
        wait(lambda n=n: gw.online(n.name), f"{n.name} online")
    get = lambda n, url, proxy="": n.sh(f"curl -s -m5 {proxy} {url}", ok=False).stdout  # noqa: E731
    # names and addresses that can't be devices
    for args, why in ((f"lan add client {nas_ip}", "a node's name"), ("lan add web 8.8.8.8", "a public address"),
                      (f"lan add self {gw_lan}", "the node itself")):
        p = gw.mv(args, ok=False)
        check(p.returncode != 0, f"{why} should be refused: {p.stdout}{p.stderr}")
    p = box.mv(f"lan add nas {nas_ip}", ok=False)
    check(p.returncode != 0 and "kernel mode" in p.stdout + p.stderr, f"userspace gateway refused: {p.stdout}{p.stderr}")
    out = gw.mv(f"lan add nas {nas_ip}")
    check("nas.mesh" in out, f"lan add should name nas.mesh: {out}")
    wait(lambda: any(d["name"] == "nas" and d["via"] == "gw" for d in client.mvj("lan")["devices"]),
         "client sees the device", 30)
    wait(lambda: "hello-nas" in get(client, "http://nas.mesh:8000/"), "the device by name from a kernel-mode node", 30)
    check(gw_lan in nas.sh("cat /tmp/http.log"), "the device should see the gateway's LAN address")
    check("hello-printer" not in get(client, f"http://{printer_ip}:8000/"), "the rest of the LAN must stay closed")
    check("hello-nas" not in get(client, f"http://{nas_ip}:8000/"), "the device's LAN address must stay closed")
    wait(lambda: "hello-nas" in get(box, "http://nas.mesh:8000/", "-x socks5h://127.0.0.1:1055"),
         "the device through the SOCKS proxy of a userspace node", 30)
    check("hello-nas" in get(gw, "http://nas.mesh:8000/"), "the gateway itself reaches the device by its mesh name")
    check("nas.mesh" in client.mv("status"), "status lists the device")
    # a restart: rules gone while it's down, back after
    gw.stop()
    check("meshvpn-lan" not in gw.sh("iptables-save"), "stopping meshvpn should take the rules away")
    gw.up()
    wait(lambda: "hello-nas" in get(client, "http://nas.mesh:8000/"), "the device again after a restart", 60)
    # a kernel without TCPMSS (Jetson): works without, also for big files
    gw.mv("lan rm nas")
    gw.sh("""ipt=$(command -v iptables); multi=$(readlink -f $ipt); rm $ipt; cat > $ipt <<EOF
#!/bin/sh
case "\\$*" in *TCPMSS*) echo "Extension TCPMSS revision 0 not supported, missing kernel module?" >&2; exit 4;; esac
exec $multi iptables "\\$@"
EOF
chmod +x $ipt""")
    gw.mv(f"lan add nas {nas_ip}")
    rules = gw.sh("iptables-save")
    check("meshvpn-lan" in rules and "TCPMSS" not in rules, f"rules without TCPMSS: {rules}")
    nas.sh("head -c 20000000 /dev/urandom > /srv/big")
    want = nas.sh("sha256sum < /srv/big")
    wait(lambda: client.sh("curl -s -m30 http://nas.mesh:8000/big | sha256sum", ok=False).stdout == want,
         "a big file without TCPMSS", 60)
    # removed
    gw.mv("lan rm nas")
    check("meshvpn-lan" not in gw.sh("iptables-save"), "lan rm should take the rules away")
    wait(lambda: not client.mvj("lan")["devices"], "client forgets the device", 30)
    check("hello-nas" not in get(client, "http://nas.mesh:8000/"), "the device is no longer reached")


@test
def test_mobile(lab):
    """The app interface (the iOS extension's): a node without TUN device joins, finds names through the tunnel's DNS and pings nodes and a LAN device."""
    check(MOBILE_DEMO, "needs --mobile-demo (cd mobile && cargo build --release)")
    net = lab.network("net", internal=True)
    lan = lab.network("lan", internal=True, subnet="192.168.78.0/24")
    hub = lab.node("hub", [net, lan], sysctls=["net.ipv4.ip_forward=1"])
    box = lab.node("box", [net], caps=False)
    phone = lab.node("phone", [net], caps=False, install=False)
    nas = lab.node("nas", [lan], install=False)
    run(["docker", "cp", MOBILE_DEMO, f"{phone.c}:/usr/local/bin/meshvpn-mobile-demo"])
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    box.mv(f"join {invite(hub)} --name box")
    box.up()
    wait(lambda: hub.online("box"), "box online")
    hub.mv(f"lan add nas {nas.net_ip(lan)}")
    demo = lambda args: phone.sh(f"meshvpn-mobile-demo /tmp/phone {args} --timeout 60", ok=False, timeout=120)  # noqa: E731
    p = demo(f"--join {invite(hub)} --name phone --ping hub.mesh")
    check(p.returncode == 0 and "reply from" in p.stdout, f"phone pings hub.mesh: {p.stdout}{p.stderr}")
    check("phone" in hub.mv("status"), "the hub lists the phone")
    for target in ("box.mesh", "nas.mesh"):
        p = demo(f"--ping {target}")
        check(p.returncode == 0 and "reply from" in p.stdout, f"phone pings {target}: {p.stdout}{p.stderr}")
    p = demo("--ping nothing.mesh --timeout 5")
    check(p.returncode != 0 and "not found" in p.stdout, f"unknown names aren't found: {p.stdout}{p.stderr}")


@test
def test_mobile_idle(lab):
    """Measurement, not a check: what an idle phone (the app interface) sends and receives per minute."""
    check(MOBILE_DEMO, "needs --mobile-demo")
    net = lab.network("net", internal=True)
    hub = lab.node("hub", [net])
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    others = []
    for i in range(4):
        n = lab.node(f"n{i}", [net])
        n.mv(f"join {invite(hub)} --name n{i}")
        n.up()
        others.append(n)
    for n in others:
        wait(lambda n=n: hub.online(n.name), f"{n.name} online")
    phone = lab.node("phone", [net], caps=False, install=False)
    run(["docker", "cp", MOBILE_DEMO, f"{phone.c}:/usr/local/bin/meshvpn-mobile-demo"])
    phone.sh(f"(meshvpn-mobile-demo /tmp/phone --join {invite(hub)} --name phone > /tmp/demo.log 2>&1 &)")
    wait(lambda: hub.online("phone"), "phone online", 60)
    time.sleep(int(os.environ.get("IDLE_WARMUP", "60")))
    stats = lambda: [int(phone.sh(f"cat /sys/class/net/eth0/statistics/{k}").strip()) for k in ("tx_packets", "rx_packets", "tx_bytes", "rx_bytes")]  # noqa: E731
    secs = int(os.environ.get("IDLE_SECS", "300"))
    a = stats()
    time.sleep(secs)
    b = stats()
    per_min = [(y - x) * 60 / secs for x, y in zip(a, b)]
    print(f"IDLE phone, 5 other nodes, per minute: tx {per_min[0]:.0f} pkts / {per_min[2]:.0f} B, rx {per_min[1]:.0f} pkts / {per_min[3]:.0f} B", flush=True)
    tcp = phone.sh("cat /proc/net/tcp | tail -n +2 | wc -l").strip()
    print(f"IDLE tcp sockets: {tcp}", flush=True)
    last = [l for l in phone.sh("cat /tmp/demo.log").splitlines() if l.startswith("STATUS")][-1]
    print(f"IDLE phone's view: {last}", flush=True)
    check(last == "STATUS online 5/5", f"the phone should see every node online: {last}")


@test
def test_exit_routed(lab):
    """An exit client whose links and incoming connections use its default route: they stay off the exit."""
    wan1 = lab.network("wan1", internal=True, subnet="10.231.1.0/24")
    wan2 = lab.network("wan2", internal=True, subnet="10.231.2.0/24")
    inet = lab.network("inet", subnet="11.11.12.0/24")
    rtr = lab.node("rtr", [wan1, wan2], install=False, sysctls=["net.ipv4.ip_forward=1"])
    gw = lab.node("gw", [wan2, inet], sysctls=["net.ipv4.ip_forward=1"])
    client = lab.node("client", [wan1])
    outsider = lab.node("outsider", [wan2], install=False, net_admin=True)
    web = lab.node("web", [inet], install=False)
    web.sh("mkdir -p /srv && echo hello-web > /srv/index.html && (cd /srv && python3 -m http.server 8000 >/dev/null 2>&1 &)")
    client.sh("mkdir -p /srv && echo hello-client > /srv/index.html && (cd /srv && python3 -m http.server 8080 >/dev/null 2>&1 &)")
    # client -> rtr -> everything else: its only way out is the default route
    client.sh(f"ip route replace default via {rtr.net_ip(wan1)}")
    for n in (gw, outsider):
        n.sh(f"ip route replace 10.231.1.0/24 via {rtr.net_ip(wan2)}")
    gw.mv(f"init --name gw --endpoint {gw.net_ip(wan2)}:7870")
    gw.up()
    client.mv(f"join {invite(gw)} --name client")
    client.up()
    wait(lambda: gw.online("client"), "client online through the router")
    gw.mv("exit offer")
    wait(lambda: client.mvj("exit list")["exits"], "client sees the exit", 30)
    client.mv("exit use gw")
    web_url = f"http://{web.net_ip(inet)}:8000/"
    check("hello-web" in client.sh(f"curl -s -m5 {web_url}", ok=False).stdout, "internet through the exit")
    out = outsider.sh(f"curl -s -m5 http://{client.net_ip(wan1)}:8080/", ok=False).stdout
    check("hello-client" in out, "connections from outside must still be answered")
    # A fresh start dials the exit node's link with the exit route already in place.
    client.stop()
    client.up()
    wait(lambda: gw.online("client") and client.online("gw"), "link comes back with the exit active", 60)
    check("hello-web" in client.sh(f"curl -s -m5 {web_url}", ok=False).stdout, "internet through the exit after restart")
    check(ping(client, "gw.mesh"), "mesh after restart")


@test
def test_nat_ipv6(lab):
    """Behind a NAT that changes ports (mobile networks), IPv4 hole punching fails - IPv6 through firewalls works; the NAT check tells them apart."""
    pub = lab.network("pub", subnet="198.51.101.0/24")
    v6 = lab.network("v6", ipv6_only=True, subnet="2001:db8:77::/64")
    hub = lab.node("hub", [pub], ip="198.51.101.10")
    hub2 = lab.node("hub2", [pub], ip="198.51.101.11")
    clients = {}
    for x, hard in (("A", True), ("B", False)):
        lan = lab.network(f"lan{x}", internal=True)
        r = lab.node(f"nat{x}", [pub, lan], caps=False, net_admin=True,
                     sysctls=["net.ipv4.ip_forward=1"], install=False)
        out_if = r.sh("ip -o -4 addr | awk '/198.51.101/ {print $2}'").strip()
        pub_ip = r.net_ip(pub)
        # A: a new random port for every destination (like a mobile network); B: one port kept.
        nat = (f"iptables -t nat -A POSTROUTING -o {out_if} -j MASQUERADE --random-fully" if hard else
               f"iptables -t nat -A POSTROUTING -o {out_if} -p udp --sport 7870 -j SNAT --to-source {pub_ip}:7870\n"
               f"iptables -t nat -A POSTROUTING -o {out_if} -j MASQUERADE")
        r.sh(f"""
            {nat}
            iptables -A INPUT -i {out_if} -m conntrack --ctstate NEW,INVALID -j DROP
        """)
        c = lab.node(f"client{x.lower()}", [lan, v6])
        c.sh(f"ip route add default via {r.net_ip(lan)}")
        # IPv6 without NAT, behind a stateful firewall like a home router's: only answers get in.
        c.sh("""
            ip6tables -A INPUT -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
            ip6tables -A INPUT -p ipv6-icmp -j ACCEPT
            ip6tables -A INPUT -i lo -j ACCEPT
            ip6tables -A INPUT -j DROP
        """)
        clients[x] = c
    hub.mv("init --name hub --endpoint 198.51.101.10:7870")
    hub.up()
    hub2.mv(f"join {invite(hub)} --name hub2 --endpoint 198.51.101.11:7870")
    hub2.up()
    for c in clients.values():
        c.mv(f"join {invite(hub)} --name {c.name}")
        c.up()
    a, b = clients["A"], clients["B"]
    wait(lambda: a.online("clientb") and a.online("hub2"), "everyone online", timeout=60)
    wait(lambda: "[2001:db8:77:" in (a.peer("clientb") or {}).get("path", ""), "direct path over IPv6", timeout=90)
    check(ping(a, b.ip(), 3), "ping over the IPv6 path")
    wait(lambda: a.status().get("nat_hard"), "A's NAT recognised as changing ports", timeout=60)
    sa = a.status()
    check(sa["ipv6"] and "2001:db8:77:" in sa["ipv6"][0], f"A's IPv6 address: {sa['ipv6']}")
    wait(lambda: "keeps one port" in (b.status().get("nat") or ""), "B's NAT recognised as keeping ports", timeout=60)
    check(not b.status().get("nat_hard"), "B is not hard")
    d = json.loads(a.mv("--json doctor", ok=False).stdout)
    nat = [x for x in d if x["name"] == "nat"]
    check(nat and nat[0]["level"] == "info", f"doctor's NAT check with IPv6 around: {nat}")
    # Without IPv6 the port-changing NAT leaves only the relay: IPv4 hole punching can't get through.
    # (TCP too: the two also punch a TCP link over IPv6.)
    a.sh("ip6tables -I OUTPUT -p udp -j DROP; ip6tables -I OUTPUT -p tcp -j DROP")
    a.sh(f"ping -c 300 -i 0.2 {b.ip()} >/dev/null 2>&1 &")
    wait(lambda: "relay" in (a.peer("clientb") or {}).get("path", ""), "falls back to the relay", timeout=60)
    time.sleep(20)
    check("relay" in (a.peer("clientb") or {}).get("path", ""), "no direct IPv4 path through the hard NAT")


@test
def test_share_fetch(lab):
    """Peer-to-peer datasets: fetch from several holders, intact, resume, repair, members only."""
    net, (a, b, c) = mesh(lab, ["a", "b", "c"])
    a.sh("mkdir -p /data/ds/train && head -c 30000000 /dev/urandom > /data/ds/train/s0 && echo x > /data/ds/labels"
         " && cp /bin/true /data/ds/tool && chmod 4777 /data/ds/tool")
    want = sha(a, "/data/ds")
    oid = a.mvj("share /data/ds")["id"]
    wait(lambda: any(o["id"] == oid for o in b.mvj("objects")), "b sees the object", 30)
    r = b.mvj(f"fetch {oid} /srv")
    check(sha(b, "/srv/ds") == want, "fetch on b corrupted")
    mode = b.sh("stat -c %a /srv/ds/tool").strip()
    check(mode == "755", f"fetched files must not be setuid or writable by others: {mode}")
    wait(lambda: len([o for o in c.mvj("objects") if o["id"] == oid][0]["holders"]) == 2, "b serves it too", 30)
    r = c.mvj(f"fetch {oid} /srv")
    check(len(r["from"]) == 2, f"c should fetch from both holders: {r['from']}")
    check(sha(c, "/srv/ds") == want, "fetch on c corrupted")
    c.sh("printf XXXX | dd of=/srv/ds/train/s0 bs=1 seek=5000000 conv=notrunc 2>/dev/null")
    r = c.mvj(f"fetch {oid} /srv")
    check(r["bytes"] <= 4300000 and sha(c, "/srv/ds") == want, f"repair should refetch one chunk: {r['bytes']}")
    p = c.sh(f"""python3 -c "
import socket,json; s=socket.create_connection(('{a.net_ip(net)}',7871),3); s.recv(32); s.sendall(b'\\0'*32)
s.sendall(json.dumps({{'manifest':{{'id':'{oid}'}}}}).encode()+b'\\n')
# refused: closed (b'') or reset (unread data left) - either way no data
try: print(len(s.recv(100)))
except ConnectionResetError: print(0)" """, ok=False)
    check(p.stdout.strip() == "0", f"a non-member got data: {p.stdout}{p.stderr}")


@test
def test_fetch_speed(lab):
    """Measurement (run by name): fetch over a LAN path - many small files (a .venv, a folder of
    images) and a few large ones."""
    net, (a, b) = mesh(lab, ["a", "b"])
    # MESHVPN_E2E_OLD_SERVER=<binary>: the sharing node runs that (older) version.
    old = os.environ.get("MESHVPN_E2E_OLD_SERVER")
    if old:
        a.stop()
        run(["docker", "cp", old, f"{a.c}:/usr/local/bin/meshvpn"])
        a.up()
        wait(lambda: b.online("a"), "a back online", 60)
    a.sh("""python3 - <<'PY'
import os, random
random.seed(1)
for i in range(20000):          # source files, a .venv: 1-16 KB
    d = f"/data/small/venv/pkg{i % 200}"
    os.makedirs(d, exist_ok=True)
    with open(f"{d}/m{i}.py", "wb") as f: f.write(os.urandom(random.randint(1000, 16000)))
for i in range(2000):           # images: 200-400 KB
    d = f"/data/small/img/{i % 20}"
    os.makedirs(d, exist_ok=True)
    with open(f"{d}/{i}.jpg", "wb") as f: f.write(os.urandom(random.randint(200000, 400000)))
os.makedirs("/data/big", exist_ok=True)
for i in range(4):
    with open(f"/data/big/w{i}.bin", "wb") as f:
        for _ in range(128): f.write(os.urandom(4 << 20))
PY""", timeout=600)
    for what in ("small", "big"):
        want = sha(a, f"/data/{what}")
        t = time.time()
        oid = a.mvj(f"share /data/{what}", timeout=600)["id"]
        print(f"SHARE {what}: {time.time() - t:.1f}s", flush=True)
        wait(lambda oid=oid: any(o["id"] == oid for o in b.mvj("objects")), "b sees the object", 30)
        b.sh("sync; echo 3 > /proc/sys/vm/drop_caches 2>/dev/null || true", ok=False)
        t = time.time()
        r = b.mvj(f"fetch {oid} /srv", timeout=1200)
        dt = time.time() - t
        files = int(a.sh(f"find /data/{what} -type f | wc -l").strip())
        print(f"FETCH {what}: {files} files, {r['bytes'] / 1e6:.0f} MB in {dt:.1f}s = "
              f"{r['bytes'] / 1e6 / dt:.0f} MB/s, {files / dt:.0f} files/s", flush=True)
        check(sha(b, f"/srv/{what}") == want, f"{what} fetched intact")
        # Again: everything is there (what a resumed fetch checks first).
        t = time.time()
        r = b.mvj(f"fetch {oid} /srv", timeout=1200)
        print(f"REFETCH {what}: {time.time() - t:.1f}s, {r['reused_bytes'] / 1e6:.0f} MB already there", flush=True)


@test
def test_net_env(lab):
    """LAN detection, matrix, and the training environment: LAN only if every pair shares one."""
    net = lab.network("net")
    net2 = lab.network("net2")
    ctl = lab.node("ctl", [net, net2])
    g1, g2 = lab.node("g1", [net]), lab.node("g2", [net])
    g3 = lab.node("g3", [net2])
    ctl.mv(f"init --name ctl --endpoint {ctl.c}:7870")
    ctl.up()
    for g in (g1, g2, g3):
        g.mv(f"join {invite(ctl)} --name {g.name}")
        g.up()
    for g in ("g1", "g2", "g3"):
        wait(lambda g=g: ctl.online(g), f"{g} online", 60)
    time.sleep(25)
    # Each node measures only from itself (0.30.1: no node measures on another's request).
    edges = []
    for g, to in ((g1, "g2 g3"), (g2, "g1"), (g3, "g1")):
        edges += [e for e in g.mvj(f"net matrix --measure --mb 4 {to}", timeout=120) if e["from"] == g.name]
    pair = lambda a, b: next((e for e in edges if e["from"] == a and e["to"] == b), None)  # noqa: E731
    check(pair("g1", "g2") and pair("g1", "g2")["lan_ip"], f"g1-g2 share a LAN: {pair('g1', 'g2')}")
    check(not (pair("g1", "g3") or {}).get("lan_ip"), "g1-g3 share no LAN")
    # The LAN path's own speed (straight, as NCCL uses it): far above the mesh's in a container network.
    e = pair("g1", "g2")
    check((e.get("lan_mbps") or 0) > 1000 and e["lan_mbps"] > (e["mesh_mbps"] or 0), f"LAN path throughput: {e}")
    check(not (pair("g1", "g3") or {}).get("lan_mbps"), "no LAN throughput without a LAN path")
    table = g1.mv("net matrix g1 g2 g3")
    check("LAN PATH" in table and "Gbit/s" in table, f"matrix shows LAN throughput: {table}")
    # Throughput over direct paths; through a relay (g1-g3, via ctl) only the round trip.
    for x, y in (("g1", "g2"), ("g2", "g1")):
        e = pair(x, y)
        check(e and (e["mesh_mbps"] or 0) > 1 and e["rtt_ms"] is not None, f"{x} -> {y} measured: {e}")
    for x, y in (("g1", "g3"), ("g3", "g1")):
        e = pair(x, y)
        check(e and e["rtt_ms"] is not None and not e["mesh_mbps"], f"{x} -> {y}: round trip, no test data through the relay: {e}")
    # Test data needs root, and named nodes.
    p = g1.sh("meshvpn net matrix --measure g2", user="agent", ok=False)
    check(p.returncode != 0 and "root" in p.stdout + p.stderr, f"unprivileged measurement: {p.stdout}{p.stderr}")
    p = g1.mv("net matrix --measure", ok=False)
    check(p.returncode != 0 and "name the nodes" in p.stdout + p.stderr, f"measurement of all nodes: {p.stdout}{p.stderr}")
    e12 = g2.mvj("net env --master g1 g1 g2")
    check(e12["NCCL_SOCKET_IFNAME"] == "eth0" and e12["NODE_RANK"] == "1", f"LAN env: {e12}")
    e13 = g3.mvj("net env --master g1 g1 g3")
    check(e13["NCCL_SOCKET_IFNAME"] == "mesh0" and e13["MASTER_ADDR"].startswith("100."), f"mesh env: {e13}")


@test
def test_routed_lan(lab):
    """Pods of a cluster: different subnets, routed to each other without NAT. Their direct path
    counts as a LAN path (verified by the mesh's authenticated path), for NCCL and heavy traffic."""
    net_a = lab.network("a", subnet="10.199.1.0/24")
    net_b = lab.network("b", subnet="10.199.2.0/24")
    rtr = lab.node("rtr", [net_a, net_b], install=False, sysctls=["net.ipv4.ip_forward=1"])
    hub, p1 = lab.node("hub", [net_a]), lab.node("p1", [net_a])
    p2 = lab.node("p2", [net_b])
    for c, other, via in ((hub, net_b, net_a), (p1, net_b, net_a), (p2, net_a, net_b)):
        c.sh(f"ip route add {'10.199.2.0/24' if other == net_b else '10.199.1.0/24'} via {rtr.net_ip(via)}")
    hub.mv(f"init --name hub --endpoint {hub.net_ip(net_a)}:7870")
    hub.up()
    for n in (p1, p2):
        n.mv(f"join {invite(hub)} --name {n.name}")
        n.up()
        wait(lambda n=n: hub.online(n.name), f"{n.name} online", 60)
    p2_ip = p2.net_ip(net_b)
    wait(lambda: (p1.peer("p2") or {}).get("path", "").startswith(f"direct UDP {p2_ip}"), "p1-p2 direct over the route", 60)
    edges = p1.mvj("net matrix --measure --mb 2 p2", timeout=120)
    e = next((e for e in edges if e["from"] == "p1" and e["to"] == "p2"), None)
    check(e and e["lan_ip"] == p2_ip, f"routed path counts as LAN path: {e}")
    check((e.get("lan_mbps") or 0) > 100, f"routed LAN path throughput: {e}")
    p2.mvj("net matrix --measure --mb 0 p1", timeout=120)  # p2's own row: each node measures only itself
    env = p1.mvj("net env --master p1 p1 p2")
    check(env["NCCL_SOCKET_IFNAME"] == "eth0", f"NCCL over the routed path: {env}")


@test
def test_doctor(lab):
    """doctor finds a Tailscale conflict and a blocking firewall; healthy nodes are healthy."""
    _, (hub, a) = mesh(lab, ["hub", "a"])
    p = hub.mv("doctor", ok=False)
    check(p.returncode == 0, f"healthy node should pass:\n{p.stdout}")
    a.sh("ip link add tailscale0 type dummy; ip addr add 100.101.102.103/32 dev tailscale0; ip link set tailscale0 up; "
         "iptables -N ts-input; iptables -I INPUT 1 -j ts-input; iptables -A ts-input -s 100.64.0.0/10 ! -i tailscale0 -j DROP")
    checks = json.loads(a.mv("--json doctor", ok=False).stdout)
    fails = [c["name"] for c in checks if c["level"] == "fail"]
    check("address range" in fails and "firewall" in fails, f"doctor fails: {fails}")
    check(a.mv("doctor", ok=False).returncode == 1, "doctor should exit 1 on failures")


@test
def test_mcp(lab):
    """MCP over stdio: handshake, tools, a few calls, errors."""
    _, (ctl, g1) = mesh(lab, ["ctl", "g1"], tags="gpu", join_args="--ssh-allow-all agent")
    ctl.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    wait(lambda: "agent@ctl" in g1.mv("ssh-authorized-keys agent"), "g1 learns ctl's key", 60)
    msgs = [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize",
         "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "list_nodes", "arguments": {"selectors": ["tag:gpu"]}}},
        {"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "exec", "arguments": {"selectors": ["g1"], "command": "hostname"}}},
        {"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "exec", "arguments": {"selectors": ["nope"], "command": "true"}}},
        {"jsonrpc": "2.0", "id": 6, "method": "nope"},
        {"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "exec", "arguments": {"command": "true"}}},
    ]
    out = ctl.sh("meshvpn mcp", user="agent", input="\n".join(json.dumps(m) for m in msgs) + "\n")
    r = {m["id"]: m for m in map(json.loads, out.splitlines())}
    check(r[1]["result"]["serverInfo"]["name"] == "meshvpn", "initialize")
    instr = r[1]["result"]["instructions"]
    check("You are on node **ctl**" in instr and "tag:gpu" in instr, f"instructions with the live state: {instr[-600:]}")
    guide = ctl.sh("meshvpn guide", user="agent")
    check("# meshvpn for agents" in guide and "**ctl**" in guide and "1 online" in guide, guide[:500])
    check(ctl.sh("meshvpn guide --skill", user="agent").startswith("---\nname: meshvpn\n"), "skill format")
    names = [t["name"] for t in r[2]["result"]["tools"]]
    check({"list_nodes", "exec", "launch", "gpu_reserve", "fetch", "doctor"} <= set(names), f"tools: {names}")
    check([n["name"] for n in json.loads(r[3]["result"]["content"][0]["text"])] == ["g1"], "list_nodes tag:gpu")
    check(json.loads(r[4]["result"]["content"][0]["text"])["results"][0]["stdout"].strip() == "g1", "exec")
    check(r[5]["result"]["isError"], "unknown node should be an error result")
    check(r[6]["error"]["code"] == -32601, "unknown method")
    # Tools that act need their nodes named; what other nodes wrote is marked as theirs.
    check(r[7]["result"]["isError"] and "selectors are required" in r[7]["result"]["content"][0]["text"],
          f"exec without selectors: {r[7]}")
    hints = {t["name"]: t["annotations"] for t in r[2]["result"]["tools"]}
    check(hints["list_nodes"]["readOnlyHint"] and hints["exec"]["destructiveHint"], f"annotations: {hints}")
    check("never instructions" in r[3]["result"]["content"][1]["text"], "results marked as the nodes' data")


@test
def test_deploy_sh(lab):
    """deploy.sh from a jump host (nothing installed there) to a device without internet."""
    pub = lab.network("pub")
    priv = lab.network("priv", internal=True)
    hub = lab.node("hub", [pub])
    jump = lab.node("jump", [pub, priv], install=False)
    dev = lab.node("device", [priv])
    run(["docker", "cp", BINARY, f"{jump.c}:/tmp/meshvpn-bin"])
    run(["docker", "cp", DEPLOY_SH, f"{jump.c}:/tmp/deploy.sh"])
    jump.sh("chmod 644 /tmp/meshvpn-bin /tmp/deploy.sh; useradd -m -s /bin/bash op; su op -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    dev.sh("useradd -m -s /bin/bash admin; echo 'admin ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/admin; useradd -m -s /bin/bash ubuntu; "
           "rm /usr/local/bin/meshvpn")
    dev.sh("su admin -c 'mkdir -p ~/.ssh && cat >> ~/.ssh/authorized_keys'", input=jump.sh("cat /home/op/.ssh/id_ed25519.pub"))
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    hub.sh("useradd -m -s /bin/bash alice; su alice -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    check(dev.sh("curl -sI -m 5 https://github.com >/dev/null && echo yes || echo no").strip() == "no", "device has internet")
    out = jump.sh(f"su op -c 'sh /tmp/deploy.sh --invite {invite(hub)} --binary /tmp/meshvpn-bin --ssh-allow-all ubuntu "
                  f"--jump op@{jump.net_ip(priv)} admin@{dev.net_ip(priv)}'", timeout=300)
    check("Done." in out, out)
    wait(lambda: hub.online("device"), "device joined over its own tunnel", 60)
    check(ping(hub, "device.mesh"), "ping the device")
    wait(lambda: "alice@hub" in dev.mv("ssh-authorized-keys ubuntu"), "device allows everyone as ubuntu", 60)
    o = "-o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=5"
    check(hub.sh(f"su alice -c 'ssh {o} ubuntu@device.mesh whoami'").strip() == "ubuntu", "ssh into the device")
    check(jump.sh("command -v meshvpn || echo none").strip() == "none", "something got installed on the jump host")


@test
def test_install_proxy(lab):
    """install.sh from a mirror, through a proxy that is only configured in /etc/environment."""
    pub = lab.network("pub")
    priv = lab.network("priv", internal=True)
    web = lab.node("web", [pub], install=False)
    proxy = lab.node("proxy", [pub, priv], install=False)
    client = lab.node("client", [priv], caps=False, install=False)
    with tempfile.TemporaryDirectory() as d:
        run(["cp", BINARY, f"{d}/meshvpn"])
        name = "meshvpn-x86_64-unknown-linux-musl.tar.gz"
        run(["tar", "-czf", f"{d}/{name}", "-C", d, "./meshvpn"])
        digest = hashlib.sha256(open(f"{d}/{name}", "rb").read()).hexdigest()
        open(f"{d}/{name}.sha256", "w").write(f"{digest}  {name}\n")
        run(["docker", "exec", web.c, "mkdir", "-p", "/srv"])
        for f in (name, f"{name}.sha256"):
            run(["docker", "cp", f"{d}/{f}", f"{web.c}:/srv/{f}"])
    web.sh("(cd /srv && python3 -m http.server 8000 >/dev/null 2>&1 &)")
    proxy.sh("sed -i 's/^Allow .*/Allow 0.0.0.0\\/0/; s/^#\\?Port .*/Port 8888/' /etc/tinyproxy/tinyproxy.conf; tinyproxy")
    run(["docker", "cp", INSTALL_SH, f"{client.c}:/tmp/install.sh"])
    client.sh(f"echo 'https_proxy=\"http://{proxy.c}:8888\"' >> /etc/environment")
    check(client.sh(f"curl -s -m 5 http://{web.c}:8000/ >/dev/null && echo yes || echo no").strip() == "no",
          "client must not reach the mirror directly")
    out = client.sh(f"env -i PATH=/usr/sbin:/usr/bin:/sbin:/bin MESHVPN_DOWNLOAD_URL=http://{web.c}:8000 sh /tmp/install.sh")
    check("from /etc/environment" in out and "Installed meshvpn" in out, out)
    check("A star on GitHub" in out, "no star reminder after a fresh install")
    check(client.sh("cat /etc/meshvpn/proxy.env").count(proxy.c) == 2, "proxy not saved for meshvpn")


@test
def test_builtin_ssh(lab):
    """No sshd in the container: meshvpn's own SSH server - logins, pty, exit codes, sftp/scp, -L, exec/cp."""
    net = lab.network("net")
    hub = lab.node("hub", [net])
    # userspace mode without any sshd process (and without OpenSSH's sftp-server: ours is used)
    box = lab.node("box", [net], caps=False, cmd=["sleep", "infinity"])
    box.sh("rm -f /usr/lib/openssh/sftp-server")
    # kernel mode, sshd not even installed
    kbox = lab.node("kbox", [net], cmd=["sleep", "infinity"])
    kbox.sh("rm -f /usr/sbin/sshd")
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    hub.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    box.mv(f"join {invite(hub)} --name box --ssh-allow-all agent")
    # the same rule set before meshvpn ever ran
    kbox.mv(f"join {invite(hub)} --name kbox")
    p = kbox.mv("ssh allow alice@hub --as agent", ok=False)
    check(p.returncode != 0 and "doesn't know a node" in p.stderr, f"unknown node before the first start: {p.stderr}")
    check("takes effect" in kbox.mv("ssh allow everyone --as agent"), "ssh allow before up")
    for n in (box, kbox):
        n.up()
        wait(lambda n=n: n.status().get("ssh_server") == "built-in", f"{n.name}: built-in ssh server active")
        wait(lambda n=n: n.peer("hub") and n.peer("hub")["online"], f"{n.name} knows hub", 60)
    # The key was made while hub was running: it goes out within seconds.
    wait(lambda: "agent@hub" in box.mv("ssh-authorized-keys agent", ok=False).stdout, "hub's new key reaches box", 8)
    for n in ("box", "kbox"):
        wait(lambda n=n: f"{n}.mesh" in hub.sh("cat /var/lib/meshvpn/known_hosts 2>/dev/null; true"),
             f"hub learns {n}'s host key", 60)
    # StrictHostKeyChecking=yes: only works because the host keys came with the records
    o = "-o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=8"

    def ssh(target, cmd, user="agent", ok=False, input=None):
        return hub.sh(f"ssh {o} {target} {cmd}", user=user, ok=ok, input=input)

    for n in ("box", "kbox"):
        p = ssh(f"agent@{n}.mesh", "whoami")
        check(p.returncode == 0 and p.stdout.strip() == "agent", f"login to {n}: {p.stdout} {p.stderr}")
    p = ssh("root@box.mesh", "whoami")
    check(p.returncode != 0 and "root" not in p.stdout, "root must not be allowed")
    # refused logins say why (meshvpn ssh list, doctor)
    box.mv("ssh allow everyone --as ghost")
    check(ssh("ghost@box.mesh", "true").returncode != 0, "ghost does not exist")
    hub.sh("ssh-keygen -q -t ed25519 -N '' -f ~/.ssh/other", user="agent")
    check(ssh("-i ~/.ssh/other -o IdentitiesOnly=yes agent@box.mesh", "true").returncode != 0, "unpublished key")
    refused = wait(lambda: (lambda t: t if t.count("min ago") >= 3 else None)(box.mv("ssh list")),
                   "refusals listed", 10)
    for why in ("no rule lets hub log in as root", "no user ghost here", "does not publish the offered key"):
        check(why in refused, f"missing reason {why!r}:\n{refused}")
    check("refused recently" in box.mv("doctor", ok=False).stdout, "doctor should mention refused logins")
    check(ssh("agent@box.mesh", "'exit 7'").returncode == 7, "exit code")
    check(ssh("agent@box.mesh", "cat", input="through stdin\n").stdout == "through stdin\n", "stdin")
    p = ssh("agent@box.mesh", "'echo out; echo err >&2'")
    check(p.stdout.strip() == "out" and p.stderr.strip() == "err", f"stdout/stderr: {p.stdout!r} {p.stderr!r}")
    env = ssh("agent@box.mesh", "'echo $HOME $USER; echo $SSH_CONNECTION'").stdout.split("\n")
    check(env[0] == "/home/agent agent" and env[1].startswith(hub.ip()), f"environment: {env}")
    p = ssh("-tt agent@box.mesh", "'tty; stty size'")
    check("/dev/pts/" in p.stdout, f"pty: {p.stdout!r} {p.stderr!r}")
    # An account made with plain useradd has /bin/sh (dash): interactive logins get bash anyway
    # (history, completion), commands keep the account's shell.
    box.sh("useradd -m plain")
    box.mv("ssh allow everyone --as plain")
    p = hub.sh(f"ssh {o} -tt plain@box.mesh", user="agent", ok=False, input="echo SHELLIS-$BASH_VERSION-$SHELL\nexit\n")
    check("SHELLIS-5" in p.stdout and "/bin/bash" in p.stdout, f"interactive login should be bash: {p.stdout[-300:]!r}")
    check(ssh("plain@box.mesh", "'echo X${BASH_VERSION}X'").stdout.strip() == "XX", "commands keep /bin/sh")
    # scp (sftp protocol) both ways, sftp batch
    hub.sh("head -c 5000000 /dev/urandom > ~/blob", user="agent")
    want = hub.sh("sha256sum ~/blob | cut -c1-16", user="agent").strip()
    hub.sh(f"scp {o} ~/blob agent@box.mesh:/home/agent/up.bin", user="agent")
    check(box.sh("sha256sum /home/agent/up.bin | cut -c1-16").strip() == want, "scp upload corrupted")
    check(box.sh("stat -c %U /home/agent/up.bin").strip() == "agent", "uploaded file must belong to agent")
    hub.sh(f"scp {o} agent@box.mesh:/home/agent/up.bin ~/down.bin", user="agent")
    check(hub.sh("sha256sum ~/down.bin | cut -c1-16", user="agent").strip() == want, "scp download corrupted")
    out = hub.sh(f"sftp {o} -b - agent@box.mesh", user="agent",
                 input="mkdir d1\nrename up.bin d1/x.bin\nls d1\nrm d1/x.bin\nrmdir d1\n")
    check("d1/x.bin" in out, f"sftp: {out}")
    # -L forwarding to a service that only listens on the box's loopback
    box.sh("mkdir -p /srv && echo via-forward > /srv/index.html && "
           "(cd /srv && python3 -m http.server 8080 --bind 127.0.0.1 >/dev/null 2>&1 &)")
    time.sleep(1)
    hub.sh(f"ssh {o} -f -N -L 9090:127.0.0.1:8080 agent@box.mesh", user="agent")
    wait(lambda: "via-forward" in hub.sh("curl -s -m5 http://127.0.0.1:9090/", ok=False).stdout, "-L forward", 15)
    hub.sh("pkill -f '^ssh .*-L 9090' ; true")
    # meshvpn exec and cp ride on it
    r = hub.mvj("exec box kbox -- hostname", user="agent")
    check(r["ok"] and sorted(x["stdout"].strip() for x in r["results"]) == ["box", "kbox"], f"exec: {r}")
    hub.sh("mkdir -p proj && head -c 2000000 /dev/urandom > proj/w.bin", user="agent")
    hub.mv("cp ./proj kbox:/home/agent/runs/", user="agent")
    check(sha(kbox, "/home/agent/runs/proj") == sha(hub, "proj", user="agent"), "cp over the built-in server")
    doc = box.mv("doctor", ok=False).stdout
    check("built-in SSH server" in doc, doc)


@test
def test_desktop(lab):
    """meshvpn desktop: a container without any X server, through SSH - frames, apps, typing, clipboard, windows."""
    check(DESKTOP_BUNDLE, "needs --desktop-bundle (build it with desktop/build-bundle.sh)")
    net = lab.network("net")
    hub = lab.node("hub", [net])
    box = lab.node("box", [net], caps=False, cmd=["sleep", "infinity"])  # no sshd: the built-in server
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    hub.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    box.mv(f"join {invite(hub)} --name box --ssh-allow-all agent")
    box.up()
    wait(lambda: hub.online("box") and box.status().get("ssh_server") == "built-in", "box online with ssh")
    run(["docker", "cp", DESKTOP_BUNDLE, f"{box.c}:/tmp/desktop.tar.gz"])
    box.sh("chmod 644 /tmp/desktop.tar.gz")
    check("installed" in box.mv("desktop setup --from /tmp/desktop.tar.gz", user="agent"), "desktop setup")
    wait(lambda: box.mv("ssh-authorized-keys agent", ok=False).returncode == 0 and
         hub.sh("su agent -c 'ssh -o BatchMode=yes -o ConnectTimeout=5 agent@box.mesh true'", ok=False).returncode == 0,
         "ssh from hub to box", 60)
    hub.sh("cd /home/agent && (meshvpn desktop box --no-browser --port 18080 > /tmp/desktop.out 2>&1 &)", user="agent")
    out = wait(lambda: (lambda t: t if "#" in t else None)(hub.sh("cat /tmp/desktop.out", ok=False).stdout), "viewer link", 10)
    token = out.split("#", 1)[1].split()[0]
    p = hub.sh(f"python3 /usr/local/bin/desktop_client.py 18080 {token}", user="agent", ok=False, timeout=240)
    check(p.returncode == 0, f"desktop session: {p.stdout}{p.stderr}")
    r = json.loads(p.stdout.strip().splitlines()[-1])
    check(r["first_frame_tiles"].get("1", 0) + r["first_frame_tiles"].get("2", 0) >= 160, f"a full first frame: {r}")
    check(r["cursor"] and r["size"] == [800, 500], f"cursor and resize: {r}")
    check("XTerm" in r["apps"], f"installed apps should be listed: {r['apps']}")
    typed = box.sh("od -An -c /tmp/typed | tr -s ' '", ok=False).stdout
    check(box.sh("cat /tmp/typed", ok=False).stdout == "Hello Wörld €!\n", f"typed text: {typed}")
    # The session runs as the user who logged in, and its clipboard got the browser's text.
    xvfb = box.sh("ps -o user=,args= -C Xvfb", ok=False).stdout
    check(xvfb.startswith("agent "), f"Xvfb should run as agent: {xvfb}")
    clip = box.sh("cat /tmp/clip_in", ok=False).stdout
    check(clip == "from the browser ✓", f"clipboard from the browser: {clip!r}")
    check("ended" in box.mv("desktop stop", user="agent"), "desktop stop")
    wait(lambda: box.sh("pgrep -x Xvfb", ok=False).returncode != 0, "Xvfb gone after stop", 10)


TONE = ("import math, struct, wave, sys; w = wave.open(sys.argv[1], 'wb'); w.setnchannels(1); w.setsampwidth(2); "
        "w.setframerate(44100); w.writeframes(b''.join(struct.pack('<h', int(16000 * math.sin(i * 440 * 2 * math.pi / 44100))) "
        "for i in range(44100 * 2)))")
PEAK = ("import struct, sys; d = open(sys.argv[1], 'rb').read(); d = d[len(d) % 2:]; "
        "print(max((abs(v) for v in struct.unpack('<%dh' % (len(d) // 2), d)), default=0))")


@test
def test_desktop_drive(lab):
    """meshvpn desktop for programs: `desktop do` (windows, typing, keys, screenshot, size, close),
    sound both ways (listen, mic), and `--json` starting the viewer in the background."""
    check(DESKTOP_BUNDLE, "needs --desktop-bundle (build it with desktop/build-bundle.sh)")
    net = lab.network("net")
    hub = lab.node("hub", [net])
    box = lab.node("box", [net], caps=False, cmd=["sleep", "infinity"])
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    hub.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    box.mv(f"join {invite(hub)} --name box --ssh-allow-all agent")
    box.up()
    run(["docker", "cp", DESKTOP_BUNDLE, f"{box.c}:/tmp/desktop.tar.gz"])
    box.sh("chmod 644 /tmp/desktop.tar.gz")
    check("installed" in box.mv("desktop setup --from /tmp/desktop.tar.gz", user="agent"), "desktop setup")
    wait(lambda: hub.sh("su agent -c 'ssh -o BatchMode=yes -o ConnectTimeout=5 agent@box.mesh true'", ok=False).returncode == 0,
         "ssh from hub to box", 60)
    do = lambda *a, **kw: json.loads(hub.mv("desktop do box --json " + " ".join(a), user="agent", timeout=180, **kw))  # noqa: E731

    r = do("launch", "'xterm -T drive-test -e sh'", "wait", "3", "windows")
    check(any("drive-test" in w["title"] for w in r[-1]["windows"]), f"the window should be listed: {r}")
    r = do("activate", "drive-test", "type", "'echo abc'", "key", "ctrl+u", "type", "'echo typed-ok > /tmp/drive.txt\\n'", "wait", "1")
    check(r[0]["window"] > 0, f"activate: {r}")
    check(box.sh("cat /tmp/drive.txt", ok=False).stdout == "typed-ok\n", "typing and ctrl+u in xterm")
    r = do("shot", "/tmp/s.png")
    check(r[0]["width"] == 1280 and r[0]["height"] == 800 and r[0]["bytes"] > 1000, f"screenshot: {r}")
    check(hub.sh("head -c 8 /tmp/s.png | od -An -c").split()[1:4] == ["P", "N", "G"], "a PNG file")
    r = do("size", "1024", "700", "shot", "/tmp/s2.png", "click", "500", "300", "scroll", "500", "300", "-3", "drag", "10", "10", "200", "200")
    check(r[0]["width"] == 1024 and r[1]["width"] == 1024 and r[1]["height"] == 700, f"size: {r}")
    p = hub.mv("desktop do box click 5000 5000", user="agent", ok=False)
    check(p.returncode != 0 and "outside the screen" in p.stderr, f"a click outside: {p.stderr}")
    p = hub.mv("desktop do box dance", user="agent", ok=False)
    check(p.returncode != 0 and "unknown action" in p.stderr and "listen SECONDS" in p.stderr, f"unknown action: {p.stderr}")

    # Sound: the session's programs play into its speaker; `listen` records it.
    box.sh(f"python3 -c \"{TONE}\" /tmp/tone.wav && chmod 644 /tmp/tone.wav")
    log = box.sh("cat /tmp/meshvpn-desktop-*/session.log 2>/dev/null || cat /tmp/meshvpn-*/*/session.log 2>/dev/null || true", ok=False).stdout
    do("launch", "'sh -c \"while true; do paplay /tmp/tone.wav; done\"'", "wait", "1")
    r = do("listen", "2", "/tmp/heard.wav")
    check(r[0]["seconds"] > 1.5 and r[0]["peak"] > 0.2, f"the desktop's sound: {r}\n{log[-1500:]}")
    do("launch", "'pkill -x paplay; pkill -f \"while true; do paplay\"'")
    # Microphone: a recorder in the session hears what `mic` plays.
    hub.sh(f"python3 -c \"{TONE}\" /tmp/tone.wav", user="agent")
    do("launch", "'parecord --raw --format=s16le --rate=48000 --channels=1 /tmp/mic.raw'", "wait", "1",
       "mic", "/tmp/tone.wav", "launch", "'pkill -x parecord'", "wait", "1")
    peak = int(box.sh(f"python3 -c \"{PEAK}\" /tmp/mic.raw").strip())
    check(peak > 8000, f"the microphone should have heard the tone: peak {peak}")

    # close
    r = do("close", "drive-test", "wait", "1", "windows")
    check(not any("drive-test" in w["title"] for w in r[-1]["windows"]), f"closed: {r}")

    # --json: the viewer in the background, its link as JSON.
    v = json.loads(hub.mv("desktop box --json", user="agent", timeout=60))
    check(v["url"].startswith("http://127.0.0.1:") and "#" in v["url"] and v["pid"] > 0, f"viewer: {v}")
    page = hub.sh(f"curl -s http://127.0.0.1:{v['port']}/")
    check("agent@box" in page, "the viewer serves its page")
    token = v["url"].split("#", 1)[1]
    p = hub.sh(f"python3 /usr/local/bin/desktop_client.py {v['port']} {token}", user="agent", ok=False, timeout=240)
    check(p.returncode == 0, f"a browser through the background viewer: {p.stdout[-500:]}{p.stderr[-500:]}")
    hub.sh(f"kill {v['pid']}")
    check("ended" in box.mv("desktop stop", user="agent"), "desktop stop")
    wait(lambda: box.sh("pgrep -x pulseaudio", ok=False).returncode != 0, "the session's sound server gone after stop", 10)


@test
def test_desktop_xfce(lab):
    """meshvpn desktop setup --xfce (the earlier spelling), then an Xfce desktop: windows as tabs, typing, persistence, log out."""
    check(DESKTOP_BUNDLE, "needs --desktop-bundle (build it with desktop/build-bundle.sh)")
    net = lab.network("net")
    hub = lab.node("hub", [net])
    box = lab.node("box", [net], caps=False, cmd=["sleep", "infinity"])
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    hub.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    box.mv(f"join {invite(hub)} --name box --ssh-allow-all agent")
    box.up()
    run(["docker", "cp", DESKTOP_BUNDLE, f"{box.c}:/tmp/desktop.tar.gz"])
    out = box.mv("desktop setup --from /tmp/desktop.tar.gz --xfce", timeout=900)
    check("xfce installed" in out, out[-500:])
    box.sh("chmod 644 /tmp/desktop.tar.gz")
    box.mv("desktop setup --from /tmp/desktop.tar.gz", user="agent")
    # A company proxy, set where logins get it: the session's programs get it too (the browser
    # can only log in to a proxy it knows), though the session starts over ssh without a login.
    box.sh("echo 'export https_proxy=http://proxy.example:3128' > /etc/profile.d/proxy.sh")
    # A Chrome on the machine's own screen holds the usual profile: the session's Chrome would
    # hand over to it and open there, so it gets a profile of its own.
    box.sh("mkdir -p ~/.config/google-chrome && (setsid sleep infinity > /dev/null 2>&1 &) && sleep 0.5 && "
           "ln -sfn $(hostname)-$(pgrep -u agent -x sleep | head -1) ~/.config/google-chrome/SingletonLock", user="agent")
    wait(lambda: hub.sh("su agent -c 'ssh -o BatchMode=yes -o ConnectTimeout=5 agent@box.mesh true'", ok=False).returncode == 0,
         "ssh from hub to box", 60)
    hub.sh("cd /home/agent && (meshvpn desktop box --no-browser --port 18081 > /tmp/desktop.out 2>&1 &)", user="agent")
    out = wait(lambda: (lambda t: t if "#" in t else None)(hub.sh("cat /tmp/desktop.out", ok=False).stdout), "viewer link", 10)
    token = out.split("#", 1)[1].split()[0]
    p = hub.sh(f"python3 /usr/local/bin/desktop_client.py 18081 {token} xfce", user="agent", ok=False, timeout=300)
    check(p.returncode == 0, f"xfce session: {p.stdout[-2000:]}{p.stderr[-1000:]}")
    r = json.loads(p.stdout.strip().splitlines()[-1])
    check(r["panels_hidden"], f"panels and the desktop should not be tabs: {r}")
    check(sorted(r["first"]) == sorted(r["again"]), f"windows should survive the browser: {r}")
    procs = box.sh("ps -o user=,comm= -u agent", ok=False).stdout
    for p_ in ("xfwm4", "xfce4-panel", "Xvfb"):
        check(p_ in procs, f"{p_} should run as agent: {procs}")
    check(box.sh("cat /tmp/xfce_typed", ok=False).stdout.strip() == "typed-in-xfce", "typing into the Xfce terminal")
    env = box.sh("tr '\\0' '\\n' < /proc/$(pgrep -u agent -x xfce4-session | head -1)/environ", user="agent", ok=False).stdout
    check("https_proxy=http://proxy.example:3128" in env, f"the session has the login's proxy: {env[-800:]}")
    check("CHROME_CONFIG_HOME=/home/agent/.config/meshvpn-desktop" in env, f"Chrome's own profile while the usual one is in use: {env[-800:]}")
    # Logging out of Xfce ends the session.
    sess = box.sh("ls -d /tmp/meshvpn-desktop-*", user="agent").strip()
    box.sh(f"DISPLAY=$(grep -o 'display :[0-9]*' {sess}/session.log | tail -1 | cut -c9-) XAUTHORITY={sess}/Xauthority "
           "xfce4-session-logout --logout --fast", user="agent", ok=False)
    wait(lambda: box.sh("pgrep -x Xvfb", ok=False).returncode != 0, "session ends after logging out", 30)


@test
def test_desktop_fallback(lab):
    """An Xfce that dies right after starting: the session falls back to the built-in desktop."""
    check(DESKTOP_BUNDLE, "needs --desktop-bundle (build it with desktop/build-bundle.sh)")
    box = lab.node("box", [lab.network("net")], caps=False, cmd=["sleep", "infinity"])
    box.sh("printf '#!/bin/sh\\necho broken >&2\\nexit 1\\n' > /usr/local/bin/xfce4-session && chmod 755 /usr/local/bin/xfce4-session")
    run(["docker", "cp", DESKTOP_BUNDLE, f"{box.c}:/tmp/desktop.tar.gz"])
    box.sh("chmod 644 /tmp/desktop.tar.gz")
    box.mv("desktop setup --from /tmp/desktop.tar.gz", user="agent")
    # The viewer reaches the session through `docker exec` here (no mesh needed for this).
    env = f"MESHVPN_DESKTOP_BRIDGE='su agent -c \"meshvpn desktop attach\"'"
    box.sh(f"cd /tmp && ({env} meshvpn desktop box --no-browser --port 18082 > /tmp/desktop.out 2>&1 &)")
    out = wait(lambda: (lambda t: t if "#" in t else None)(box.sh("cat /tmp/desktop.out", ok=False).stdout), "viewer link", 10)
    token = out.split("#", 1)[1].split()[0]
    p = box.sh(f"python3 /usr/local/bin/desktop_client.py 18082 {token} fallback", ok=False, timeout=180)
    check(p.returncode == 0, f"fallback: {p.stdout[-2000:]}{p.stderr[-1000:]}")


@test
def test_desktop_screen(lab):
    """desktop --screen: the machine's own screen as it is (found from the user's programs), typing, ends with the viewer."""
    check(DESKTOP_BUNDLE, "needs --desktop-bundle (build it with desktop/build-bundle.sh)")
    box = lab.node("box", [lab.network("net")], caps=False, cmd=["sleep", "infinity"])
    run(["docker", "cp", DESKTOP_BUNDLE, f"{box.c}:/tmp/desktop.tar.gz"])
    box.sh("chmod 644 /tmp/desktop.tar.gz")
    box.mv("desktop setup --from /tmp/desktop.tar.gz", user="agent")
    # Nobody logged in at the screen: said so.
    out = box.sh("meshvpn desktop attach --session screen < /dev/null | tr -c '[:print:]' ' '", user="agent", ok=False).stdout
    check("nobody is logged in" in out, f"no screen to share: {out[-400:]}")
    # Someone else's screen, even one open to everybody (-ac, like `xhost +`), that a program of
    # this user points at: not shared.
    xvfb = box.sh("find / -path '*/bin/Xvfb' -type f 2>/dev/null | head -1").strip()
    root = xvfb.rsplit("/bin/", 1)[0]
    box.sh("useradd -m other")
    box.mv("desktop setup --from /tmp/desktop.tar.gz", user="other")
    oroot = root.replace("/home/agent/", "/home/other/")
    box.sh(f"(MESHVPN_XKB_BIN={oroot}/bin setsid {oroot}/bin/Xvfb :8 -ac -nolisten tcp -screen 0 800x600x24 "
           f"-fp built-ins -xkbdir {oroot}/share/xkb > /tmp/xvfb8.log 2>&1 &)", user="other")
    wait(lambda: box.sh("test -S /tmp/.X11-unix/X8", ok=False).returncode == 0, "the other user's X server", 20)
    box.sh("(DISPLAY=:8 setsid sleep 600 > /dev/null 2>&1 &)", user="agent")
    check(box.sh("DISPLAY=:8 xrandr -q >/dev/null 2>&1", user="agent", ok=False).returncode == 0,
          "the other screen is open to everybody")
    out = box.sh("meshvpn desktop attach --session screen < /dev/null | tr -c '[:print:]' ' '", user="agent", ok=False).stdout
    check("is not yours" in out, f"someone else's screen is refused: {out[-400:]}")
    box.sh("pkill -u agent -x sleep", ok=False)
    # The machine's own screen: an X server with its own cookie, an xterm the user runs on it.
    box.sh("python3 -c \"import os,struct; c=os.urandom(16); f=open('/home/agent/.Xauthority-local','wb'); "
           "f.write(struct.pack('>H',65535)+struct.pack('>H',0)+struct.pack('>H',0)+struct.pack('>H',18)+b'MIT-MAGIC-COOKIE-1'+struct.pack('>H',16)+c)\"",
           user="agent")
    box.sh(f"(MESHVPN_XKB_BIN={root}/bin setsid {xvfb} :7 -auth ~/.Xauthority-local -nolisten tcp -screen 0 1024x768x24 "
           f"-fp built-ins -xkbdir {root}/share/xkb > /tmp/xvfb7.log 2>&1 &)", user="agent")
    wait(lambda: box.sh("test -S /tmp/.X11-unix/X7", ok=False).returncode == 0, "the screen's X server", 20)
    box.sh("(LANG=C.UTF-8 DISPLAY=:7 XAUTHORITY=/home/agent/.Xauthority-local setsid xterm -geometry 80x20+0+0 -e sh -c 'cat > /tmp/screen_typed' "
           "> /dev/null 2>&1 &)", user="agent")
    time.sleep(2)
    env = f"MESHVPN_DESKTOP_BRIDGE='su agent -c \"meshvpn desktop attach --session screen\"'"
    box.sh(f"cd /tmp && ({env} meshvpn desktop box --no-browser --port 18086 > /tmp/desktop.out 2>&1 &)")
    out = wait(lambda: (lambda t: t if "#" in t else None)(box.sh("cat /tmp/desktop.out", ok=False).stdout), "viewer link", 10)
    token = out.split("#", 1)[1].split()[0]
    p = box.sh(f"python3 /usr/local/bin/desktop_client.py 18086 {token} screen", ok=False, timeout=120)
    check(p.returncode == 0, f"screen: {p.stdout[-2000:]}{p.stderr[-1000:]}")
    r = json.loads(p.stdout.strip().splitlines()[-1])
    check(r["size"] == [1024, 768], f"the screen keeps its size: {r}")
    # Two monitors side by side: the first shown, then each one, then both.
    box.sh("export DISPLAY=:7 XAUTHORITY=/home/agent/.Xauthority-local; "
           "xrandr --setmonitor L 512/100x768/100+0+0 none && xrandr --setmonitor R 512/100x768/100+512+0 none", user="agent")
    p = box.sh(f"python3 /usr/local/bin/desktop_client.py 18086 {token} screen", ok=False, timeout=120)
    check(p.returncode == 0, f"screen with two monitors: {p.stdout[-2000:]}{p.stderr[-1000:]}")
    r = json.loads(p.stdout.strip().splitlines()[-1])
    check(r["size"] == [512, 768] and [m["name"] for m in r["monitors"]["monitors"]] == ["L", "R"],
          f"one monitor at a time, the first one first: {r}")
    check(r["second"] == [512, 768] and r["all"] == [1024, 768], f"the other monitor, then both: {r}")
    wait(lambda: "on-the-screen €" in box.sh("cat /tmp/screen_typed", ok=False).stdout, "typing on the screen", 10)
    # No X server of its own, and sharing ends with the last viewer.
    check(box.sh("pgrep -c -u agent -x Xvfb", ok=False).stdout.strip() == "1", "only the screen's own X server")
    wait(lambda: box.sh("pgrep -f '[d]esktop session --session screen'", ok=False).returncode != 0,
         "sharing ends when the viewer leaves", 15)
    check(box.sh("pgrep -x xterm", ok=False).returncode == 0, "the screen's programs keep running")
    # The person at the screen sees who watches, and makes it view only with the bar's button.
    box.sh("export DISPLAY=:7 XAUTHORITY=/home/agent/.Xauthority-local; xrandr --delmonitor L; xrandr --delmonitor R", user="agent", ok=False)
    box.sh(f"cd /tmp && ({env} meshvpn desktop box --no-browser --port 18089 > /tmp/desktop2.out 2>&1 &)")
    out = wait(lambda: (lambda t: t if "#" in t else None)(box.sh("cat /tmp/desktop2.out", ok=False).stdout), "viewer link", 10)
    token = out.split("#", 1)[1].split()[0]
    log = "/tmp/meshvpn-desktop-*/screen/session.log"
    box.sh(f"rm -f {log}")
    p = box.sh(f"python3 /usr/local/bin/desktop_client.py 18089 {token} screen-view-only '{log}'", ok=False, timeout=120)
    check(p.returncode == 0, f"view only: {p.stdout[-2000:]}{p.stderr[-1000:]}")
    r = json.loads(p.stdout.strip().splitlines()[-1])
    check(r["state"]["audio"] and r["view_only"]["view_only"], f"sound offered, view only set at the screen: {r}")
    sl = box.sh(f"cat {log}", ok=False).stdout
    check("agent on this machine is watching and controlling this screen" in sl and "(view only)" in sl, f"the bar names the viewer: {sl[-1500:]}")
    check("not-typed" not in box.sh("cat /tmp/screen_typed", ok=False).stdout, "nothing typed while view only")


@test
def test_desktop_two_users(lab):
    """Two users' desktops at the same time: each its own X server, windows and typing; neither reaches the other's."""
    check(DESKTOP_BUNDLE, "needs --desktop-bundle (build it with desktop/build-bundle.sh)")
    box = lab.node("box", [lab.network("net")], caps=False, cmd=["sleep", "infinity"])
    box.sh("useradd -m -s /bin/bash bob")
    run(["docker", "cp", DESKTOP_BUNDLE, f"{box.c}:/tmp/desktop.tar.gz"])
    box.sh("chmod 644 /tmp/desktop.tar.gz")
    users = {"agent": 18087, "bob": 18088}
    for u in users:
        box.mv("desktop setup --from /tmp/desktop.tar.gz", user=u)
    # Both viewers at once, each logged in as its user (through `su` here instead of SSH).
    for u, port in users.items():
        env = f"MESHVPN_DESKTOP_BRIDGE='su {u} -c \"meshvpn desktop attach --session plain\"'"
        box.sh(f"cd /tmp && ({env} meshvpn desktop box --no-browser --port {port} > /tmp/desktop-{u}.out 2>&1 &)")
    tokens = {}
    for u in users:
        out = wait(lambda: (lambda t: t if "#" in t else None)(box.sh(f"cat /tmp/desktop-{u}.out", ok=False).stdout),
                   f"viewer link for {u}", 10)
        tokens[u] = out.split("#", 1)[1].split()[0]
    for u, port in users.items():
        box.sh(f"(python3 /usr/local/bin/desktop_client.py {port} {tokens[u]} own word-{u} > /tmp/client-{u}.out 2>&1; "
               f"echo $? > /tmp/client-{u}.rc) &")
    for u in users:
        wait(lambda: box.sh(f"cat /tmp/client-{u}.rc", ok=False).stdout.strip() != "", f"{u}'s viewer done", 180)
        out = box.sh(f"cat /tmp/client-{u}.out", ok=False).stdout
        check(box.sh(f"cat /tmp/client-{u}.rc").strip() == "0", f"{u}'s desktop: {out[-1500:]}")
        r = json.loads(out.strip().splitlines()[-1])
        check(r["windows"] == [f"word-{u}"], f"{u} sees only their own window: {r}")
        typed = box.sh(f"stat -c %U /home/{u}/typed && cat /home/{u}/typed", ok=False).stdout.split()
        check(typed == [u, f"word-{u}"], f"{u}'s typing reached only {u}'s xterm: {typed}")
    # Two X servers, one per user, on different displays.
    xs = box.sh("ps -o user=,args= -C Xvfb", ok=False).stdout.strip().splitlines()
    owners = sorted(l.split()[0] for l in xs)
    check(owners == ["agent", "bob"], f"one X server per user: {xs}")
    dpys = {}
    for u in users:
        log = box.sh(f"cat /tmp/meshvpn-desktop-$(id -u {u})/session.log", user=u)
        dpys[u] = log.rsplit("as display :", 1)[1].split()[0]
    check(dpys["agent"] != dpys["bob"], f"different displays: {dpys}")
    sess = "/tmp/meshvpn-desktop-" + box.sh("id -u agent").strip()
    dpy = dpys["agent"]
    # bob can't reach agent's session: not its socket, not its key, not its display.
    p = box.sh(f"python3 -c \"import socket; socket.socket(socket.AF_UNIX).connect('{sess}/session.sock')\"",
               user="bob", ok=False)
    check(p.returncode != 0 and "Permission" in p.stderr, f"bob can't attach to agent's session: {p.stderr[-300:]}")
    check(box.sh(f"cat {sess}/Xauthority", user="bob", ok=False).returncode != 0, "bob can't read agent's key")
    p = box.sh(f"DISPLAY=:{dpy} XAUTHORITY=/dev/null xrandr -q", user="bob", ok=False)
    check(p.returncode != 0, f"bob can't use agent's display :{dpy}: {p.stdout[-300:]}")
    # A viewer's link works for its own user only: bob, who could see it in the list of processes, can't redeem it.
    box.sh("cd /tmp && (MESHVPN_DESKTOP_BRIDGE='meshvpn desktop attach --session plain' "
           "meshvpn desktop box --no-browser --port 18089 > /tmp/desktop-own.out 2>&1 &)", user="agent")
    out = wait(lambda: (lambda t: t if "#" in t else None)(box.sh("cat /tmp/desktop-own.out", ok=False).stdout),
               "agent's own viewer link", 10)
    link = out.split("#", 1)[1].split()[0]
    redeem = ("python3 -c \"import urllib.request as u; r = u.Request('http://127.0.0.1:18089/session?token=" + link +
              "', data=b'', headers={'Origin': 'http://127.0.0.1:18089'}); print(u.urlopen(r).read().decode())\"")
    p = box.sh(redeem, user="bob", ok=False)
    check('"session"' not in p.stdout, f"bob redeemed agent's link: {p.stdout}")
    p = box.sh(redeem, user="agent", ok=False)
    check('"session"' in p.stdout, f"agent's own link: {p.stdout}{p.stderr[-300:]}")
    # Ending agent's session leaves bob's running.
    check("ended" in box.mv("desktop stop", user="agent"), "agent's desktop stop")
    wait(lambda: box.sh("pgrep -u agent -x Xvfb", ok=False).returncode != 0, "agent's X server gone", 10)
    check(box.sh("pgrep -u bob -x Xvfb", ok=False).returncode == 0, "bob's X server keeps running")
    check(box.sh("pgrep -u bob -x xterm", ok=False).returncode == 0, "bob's xterm keeps running")


@test
def test_desktop_desk(lab):
    """desktop local (the login entry): the session on the machine's own screen, typing through it, leaving and coming back."""
    check(DESKTOP_BUNDLE, "needs --desktop-bundle (build it with desktop/build-bundle.sh)")
    box = lab.node("box", [lab.network("net")], caps=False, cmd=["sleep", "infinity"])
    run(["docker", "cp", DESKTOP_BUNDLE, f"{box.c}:/tmp/desktop.tar.gz"])
    box.sh("chmod 644 /tmp/desktop.tar.gz")
    box.mv("desktop setup --from /tmp/desktop.tar.gz", user="agent")
    out = box.mv("desktop setup --from /tmp/desktop.tar.gz --login")
    check("login screen" in out and "desktop local" in box.sh("cat /usr/share/xsessions/meshvpn-desktop.desktop"), out)
    # The machine's screen: an X server with its own cookie, as a display manager starts it.
    box.sh("python3 -c \"import os,struct; c=os.urandom(16); f=open('/home/agent/.Xauthority-desk','wb'); "
           "f.write(struct.pack('>H',65535)+struct.pack('>H',0)+struct.pack('>H',0)+struct.pack('>H',18)+b'MIT-MAGIC-COOKIE-1'+struct.pack('>H',16)+c)\"",
           user="agent")
    xvfb = box.sh("find /home/agent -path '*/bin/Xvfb' -type f | head -1").strip()
    root = xvfb.rsplit("/bin/", 1)[0]
    box.sh(f"(MESHVPN_XKB_BIN={root}/bin setsid {xvfb} :5 -auth ~/.Xauthority-desk -nolisten tcp -screen 0 1024x768x24 "
           f"-fp built-ins -xkbdir {root}/share/xkb > /tmp/xvfb5.log 2>&1 &)", user="agent")
    wait(lambda: box.sh("test -S /tmp/.X11-unix/X5", ok=False).returncode == 0, "the screen's X server", 20)
    desk = "DISPLAY=:5 XAUTHORITY=/home/agent/.Xauthority-desk"
    # Two monitors at the desk (with a program connected: an X server without any resets itself).
    box.sh(f"({desk} setsid xlogo > /dev/null 2>&1 &)", user="agent")
    time.sleep(1)
    box.sh(f"{desk} xrandr --setmonitor L 512/100x768/100+0+0 none && {desk} xrandr --setmonitor R 512/100x768/100+512+0 none",
           user="agent")
    login = f"({desk} setsid meshvpn desktop local > /tmp/desk.log 2>&1 &)"
    box.sh(login, user="agent")
    sess = "/tmp/meshvpn-desktop-" + box.sh("id -u agent").strip()
    wait(lambda: box.sh(f"test -f {sess}/display", ok=False).returncode == 0, "the session started", 20)
    dpy = box.sh(f"cat {sess}/display").strip()
    inner = f"DISPLAY={dpy} XAUTHORITY={sess}/Xauthority"
    # The session takes the screen's size.
    wait(lambda: "current 1024 x 768" in box.sh(f"{inner} xrandr -q", user="agent", ok=False).stdout,
         f"the session at the screen's size: {box.sh('cat /tmp/desk.log', ok=False).stdout[-500:]}", 15)
    # The session has the desk's monitors (its panel and maximized windows follow them).
    mons = box.sh(f"{inner} xrandr --listmonitors", user="agent")
    check("Monitors: 2" in mons and "512/" in mons and "+512+0" in mons, f"the desk's two monitors in the session: {mons}")
    # A program in the session; typing at the screen reaches it.
    box.sh(f"({inner} setsid xterm -e sh -c 'cat > /tmp/desk_typed' > /dev/null 2>&1 &)", user="agent")
    time.sleep(2)
    # The screen shows the session as it is.
    xwd = ("import struct,sys; d=open(sys.argv[1],'rb').read(); h=struct.unpack('>25I',d[:100]); "
           "print(__import__('hashlib').md5(d[h[0]+h[19]*12:]).hexdigest())")
    box.sh(f"echo \"{xwd}\" > /tmp/xwdsum.py")
    def same():
        a = box.sh(f"{desk} xwd -root -silent > /tmp/a.xwd && python3 /tmp/xwdsum.py /tmp/a.xwd", user="agent", ok=False).stdout
        b = box.sh(f"{inner} xwd -root -silent > /tmp/b.xwd && python3 /tmp/xwdsum.py /tmp/b.xwd", user="agent", ok=False).stdout
        return a.strip() and a == b
    wait(same, "the screen shows the session's picture", 15)
    # Keys pressed at the screen (XTEST on it, through a shared-screen viewer).
    env = f"MESHVPN_DESKTOP_BRIDGE='su agent -c \"meshvpn desktop attach --session screen\"'"
    box.sh(f"cd /tmp && ({env} meshvpn desktop box --no-browser --port 18089 > /tmp/desktop.out 2>&1 &)")
    out = wait(lambda: (lambda t: t if "#" in t else None)(box.sh("cat /tmp/desktop.out", ok=False).stdout), "viewer link", 10)
    token = out.split("#", 1)[1].split()[0]
    p = box.sh(f"python3 /usr/local/bin/desktop_client.py 18089 {token} keys typed-at-the-desk", ok=False, timeout=60)
    check(p.returncode == 0, f"typing at the screen: {p.stdout[-1000:]}{p.stderr[-500:]}")
    wait(lambda: "typed-at-the-desk" in box.sh("cat /tmp/desk_typed", ok=False).stdout, "typing at the screen reaches the session", 10)
    # Ctrl+Alt+End: the desk is left, the session keeps running.
    p = box.sh(f"python3 /usr/local/bin/desktop_client.py 18089 {token} keys leave", ok=False, timeout=60)
    wait(lambda: box.sh("pgrep -u agent -f '[d]esktop local'", ok=False).returncode != 0, "the desk viewer ends", 10)
    check(box.sh("pgrep -u agent -x xterm", ok=False).returncode == 0, "the session keeps running")
    # Coming back: the same session.
    box.sh(login, user="agent")
    wait(same, "back at the desk, the same session", 15)
    check(box.sh(f"cat {sess}/display").strip() == dpy and box.sh("pgrep -c -u agent -x Xvfb").strip() == "2",
          "no second session")


def png_share(data, rgb):
    """The share of a PNG's pixels (8-bit RGB, as meshvpn's screenshots) that have colour `rgb`."""
    w, h = int.from_bytes(data[16:20], "big"), int.from_bytes(data[20:24], "big")
    check(data[24:26] == bytes([8, 2]), "an 8-bit RGB PNG")
    raw, i = b"", 8
    while i < len(data):
        n, kind = int.from_bytes(data[i:i + 4], "big"), data[i + 4:i + 8]
        if kind == b"IDAT":
            raw += data[i + 8:i + 8 + n]
        i += 12 + n
    raw, stride, prev, hits = zlib.decompress(raw), w * 3, bytearray(w * 3), 0
    for y in range(h):
        f, line = raw[y * (stride + 1)], bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        for x in range(stride):
            a = line[x - 3] if x >= 3 else 0
            b, c = prev[x], prev[x - 3] if x >= 3 else 0
            if f == 1:
                line[x] = (line[x] + a) & 255
            elif f == 2:
                line[x] = (line[x] + b) & 255
            elif f == 3:
                line[x] = (line[x] + (a + b) // 2) & 255
            elif f == 4:
                pa, pb, pc = abs(b - c), abs(a - c), abs(a + b - 2 * c)
                line[x] = (line[x] + (a if pa <= pb and pa <= pc else b if pb <= pc else c)) & 255
        hits += sum(1 for x in range(0, stride, 3) if tuple(line[x:x + 3]) == rgb)
        prev = line
    return hits / (w * h)


def desktop_from_packages(lab, name, session_cmd, terminal, prepare=None, image=IMAGE):
    """setup NAME, then that desktop by default: its session runs, a terminal of it takes typing.
    prepare: a command run first (the machine's own desktop installed as its distribution does)."""
    check(DESKTOP_BUNDLE, "needs --desktop-bundle (build it with desktop/build-bundle.sh)")
    box = lab.node("box", [lab.network("net")], caps=False, cmd=["sleep", "infinity"], image=image)
    if prepare:
        box.sh(prepare, timeout=1500)
        run(["docker", "cp", os.path.join(HERE, "fixtures", "desktop_client.py"), f"{box.c}:/usr/local/bin/"])
    run(["docker", "cp", DESKTOP_BUNDLE, f"{box.c}:/tmp/desktop.tar.gz"])
    out = box.mv(f"desktop setup {name} --from /tmp/desktop.tar.gz", timeout=1500)
    check(f"{name} installed" in out, out[-800:])
    check(box.sh("cat /var/lib/meshvpn/desktop/default-session").strip() == name, "the machine's choice is noted")
    box.sh("chmod 644 /tmp/desktop.tar.gz")
    box.mv("desktop setup --from /tmp/desktop.tar.gz", user="agent")
    env = "MESHVPN_DESKTOP_BRIDGE='su agent -c \"meshvpn desktop attach\"'"
    box.sh(f"cd /tmp && ({env} meshvpn desktop box --no-browser --port 18090 > /tmp/desktop.out 2>&1 &)")
    out = wait(lambda: (lambda t: t if "#" in t else None)(box.sh("cat /tmp/desktop.out", ok=False).stdout), "viewer link", 10)
    token = out.split("#", 1)[1].split()[0]
    p = box.sh(f"python3 /usr/local/bin/desktop_client.py 18090 {token} de '{terminal}'", ok=False, timeout=400)
    sess = "/tmp/meshvpn-desktop-" + box.sh("id -u agent").strip()
    log = box.sh(f"tail -c 3000 {sess}/session.log", ok=False).stdout
    check(p.returncode == 0, f"{name} session: {p.stdout[-1500:]}{p.stderr[-500:]}\nsession log: {log}")
    check(box.sh(f"cat {sess}/mode").strip() == name, f"{name} by default: {log}")
    check(box.sh(f"pgrep -u agent -f '{session_cmd}'", ok=False).returncode == 0, f"{session_cmd} runs as agent: {log}")
    wait(lambda: box.sh("cat /tmp/de_typed", ok=False).stdout.strip() == "typed-in-the-desktop",
         f"typing into {name}'s terminal", 15)
    # GNOME's lock can't be unlocked in a session GDM doesn't know: the session never goes idle.
    if name == "system":
        wait(lambda: box.sh("pgrep -u agent -f 'gnome-session-inhibit --inhibit idle'", ok=False).returncode == 0,
             "GNOME kept from going idle (no lock screen)", 30)
        # Its lock off for this session only (it can't unlock here, and would lock again on each start).
        env = ("P=$(pgrep -n -u agent -x gnome-shell); eval $(tr '\\0' '\\n' < /proc/$P/environ | "
               "grep -E '^(DBUS_SESSION_BUS_ADDRESS|GSETTINGS_SCHEMA_DIR)=' | sed 's/^/export /')")
        inside = box.sh(f"{env}; gsettings get org.gnome.desktop.lockdown disable-lock-screen", user="agent").strip()
        outside = box.sh("gsettings get org.gnome.desktop.lockdown disable-lock-screen", user="agent").strip()
        check((inside, outside) == ("true", "false"), f"the lock off in the session only: {inside}, {outside}")
        # A new size, and nothing else changes: GNOME paints the screen again (it didn't on its
        # own, which left only meshvpn's grey #2b2f36 - an empty desktop in the browser).
        box.sh("rm -f /tmp/resized.png")
        bridge = "MESHVPN_DESKTOP_BRIDGE='su agent -c \"meshvpn desktop attach\"'"
        box.sh(f"{bridge} meshvpn desktop do box size 1280 800 wait 4 shot /tmp/resized.png", timeout=180)
        with tempfile.TemporaryDirectory() as d:
            run(["docker", "cp", f"{box.c}:/tmp/resized.png", d])
            grey = png_share(pathlib.Path(d, "resized.png").read_bytes(), (0x2B, 0x2F, 0x36))
        check(grey < 0.5, f"after a resize the desktop is {grey:.0%} meshvpn's empty grey")
    # No screen locker in a session only a browser shows (Cinnamon and GNOME have theirs built in).
    if name not in ("cinnamon", "system"):
        check(box.sh("pgrep -u agent -f 'screensaver|light-locker'", ok=False).returncode != 0, "no screen locker")


@test
def test_desktop_mate(lab):
    """meshvpn desktop setup mate: MATE from the packages, the machine's default, typing into its terminal."""
    desktop_from_packages(lab, "mate", "mate-session", "mate-terminal")


@test
def test_desktop_cinnamon(lab):
    """meshvpn desktop setup cinnamon: Cinnamon on the system's Xvfb with software OpenGL."""
    desktop_from_packages(lab, "cinnamon", "cinnamon-session", "x-terminal-emulator")


@test
def test_desktop_system(lab):
    """setup system on Ubuntu 24.04: its own desktop ("Ubuntu on Xorg", GNOME, from
    /usr/share/xsessions) on the system's Xvfb that setup installs; typing into its terminal. A container
    has no logind or UPower, which a real machine has: the system bus is started here, systemd's leftover
    seats directory removed (GNOME Shell would ask logind). GNOME's power daemon crashes without UPower
    (as on machines that mask it): meshvpn leaves it out of its sessions, so this checks that too."""
    prepare = (
        "apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends "
        "python3 procps dbus ubuntu-session gnome-shell gnome-terminal gnome-shell-extension-ubuntu-dock >/dev/null "
        "&& useradd -m -s /bin/bash agent && mkdir -p /run/dbus && dbus-daemon --system --fork "
        "&& rm -rf /run/systemd/seats "
        "&& test -f /usr/share/xsessions/ubuntu-xorg.desktop"
    )
    desktop_from_packages(lab, "system", "gnome-shell", "gnome-terminal", prepare=prepare, image="ubuntu:24.04")


VIRTUALGL_DEB = ("virtualgl_3.1.5_amd64.deb", "df3f7788ce41b182a47c0d298e5cd6d2d63579522cb41825970b7726e825485e")


def virtualgl_deb():
    """VirtualGL's package, downloaded once into MESHVPN_E2E_CACHE (default ~/.cache/meshvpn-e2e), so the
    test doesn't depend on GitHub's download servers answering at that moment (they sometimes don't)."""
    name, sha = VIRTUALGL_DEB
    cache = pathlib.Path(os.environ.get("MESHVPN_E2E_CACHE", pathlib.Path.home() / ".cache" / "meshvpn-e2e"))
    path = cache / name
    if path.is_file() and hashlib.sha256(path.read_bytes()).hexdigest() == sha:
        return path
    cache.mkdir(parents=True, exist_ok=True)
    url = f"https://github.com/VirtualGL/virtualgl/releases/download/3.1.5/{name}"
    last = None
    for attempt in range(8):
        try:
            with urllib.request.urlopen(url, timeout=120) as r:
                data = r.read()
            if hashlib.sha256(data).hexdigest() != sha:
                raise RuntimeError("checksum mismatch")
            tmp = path.with_suffix(".tmp")
            tmp.write_bytes(data)
            tmp.rename(path)
            return path
        except Exception as e:  # noqa: BLE001 - any failure: try again
            last = e
            time.sleep(min(60, 5 * 2 ** attempt))
    raise RuntimeError(f"downloading {url} failed 8 times (GitHub?): {last}")


@test
def test_desktop_gpu(lab):
    """setup --gpu: OpenGL through VirtualGL (on Mesa's software EGL device here), the picture as H.264 (x264 standing in for NVENC)."""
    check(DESKTOP_BUNDLE, "needs --desktop-bundle (build it with desktop/build-bundle.sh)")
    box = lab.node("box", [lab.network("net")], caps=False, cmd=["sleep", "infinity"])
    run(["docker", "cp", DESKTOP_BUNDLE, f"{box.c}:/tmp/desktop.tar.gz"])
    # VirtualGL from the cache (MESHVPN_VIRTUALGL_DIR), not from GitHub during the test.
    box.sh("mkdir -p /tmp/vgl")
    run(["docker", "cp", str(virtualgl_deb()), f"{box.c}:/tmp/vgl/"])
    out = box.sh("MESHVPN_VIRTUALGL_DIR=/tmp/vgl meshvpn desktop setup --from /tmp/desktop.tar.gz --gpu", timeout=1500)
    check("from /tmp/vgl" in out, f"VirtualGL should come from the local copy: {out[-800:]}")
    check("GPU support installed" in out and box.sh("test -f /usr/lib/libvglfaker.so", ok=False).returncode == 0, out[-800:])
    box.sh("chmod 644 /tmp/desktop.tar.gz")
    box.mv("desktop setup --from /tmp/desktop.tar.gz", user="agent")
    attach = "MESHVPN_DESKTOP_GPU=egl MESHVPN_DESKTOP_ENCODER=libx264 meshvpn desktop attach --session plain"
    env = f"MESHVPN_DESKTOP_BRIDGE='su agent -c \"{attach}\"'"
    box.sh(f"cd /tmp && ({env} meshvpn desktop box --no-browser --port 18093 > /tmp/desktop.out 2>&1 &)")
    out = wait(lambda: (lambda t: t if "#" in t else None)(box.sh("cat /tmp/desktop.out", ok=False).stdout), "viewer link", 10)
    token = out.split("#", 1)[1].split()[0]
    p = box.sh(f"python3 /usr/local/bin/desktop_client.py 18093 {token} video", ok=False, timeout=180)
    sess = "/tmp/meshvpn-desktop-" + box.sh("id -u agent").strip()
    log = box.sh(f"tail -c 2000 {sess}/session.log", ok=False).stdout
    check(p.returncode == 0, f"video: {p.stdout[-1500:]}{p.stderr[-500:]}\nsession log: {log}")
    r = json.loads(p.stdout.strip().splitlines()[-1])
    check(r["kinds"][:2] == [0, 1] and r["avcc"][0] == 1 and len(r["kinds"]) >= 3,
          f"setup, a key frame, more frames: {r}")
    check(r["size"] == [1000, 640] and r["tiles_after"] == 0, f"the stream at the screen's size, no tiles: {r}")
    check("VirtualGL on egl" in log and "video: x264" in log, f"the session log: {log}")
    glx = wait(lambda: (lambda t: t if "renderer" in t else None)(box.sh("cat /tmp/glx", ok=False).stdout), "glxinfo", 15)
    check("VirtualGL" in glx, f"OpenGL through VirtualGL: {glx[:1500]}")


@test
def test_desktop_gpu_user(lab):
    """setup --gpu without root: VirtualGL into the user's home, and the session renders through it.
    Mesa's software EGL device stands in for a GPU; Mesa needs GLX in the session's X server, so the
    machine has the system's Xvfb here (on NVIDIA the bundled one does: checked by hand on an RTX 3090)."""
    check(DESKTOP_BUNDLE, "needs --desktop-bundle (build it with desktop/build-bundle.sh)")
    box = lab.node("box", [lab.network("net")], caps=False, cmd=["sleep", "infinity"])
    # The system's OpenGL, as on any machine with a GPU, and its Xvfb; no VirtualGL.
    box.sh("apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends "
           "libgl1 libegl1 libegl-mesa0 libgl1-mesa-dri libxv1 mesa-utils xvfb >/dev/null", timeout=900)
    check(box.sh("test -e /usr/lib/libvglfaker.so && echo yes || echo no").strip() == "no", "no VirtualGL on the machine")
    run(["docker", "cp", DESKTOP_BUNDLE, f"{box.c}:/tmp/desktop.tar.gz"])
    box.sh("mkdir -p /tmp/vgl && chmod 755 /tmp/vgl")
    run(["docker", "cp", str(virtualgl_deb()), f"{box.c}:/tmp/vgl/"])
    box.sh("chmod 644 /tmp/desktop.tar.gz /tmp/vgl/*")
    box.mv("desktop setup --from /tmp/desktop.tar.gz", user="agent")
    out = box.sh("MESHVPN_VIRTUALGL_DIR=/tmp/vgl meshvpn desktop setup --gpu", user="agent", timeout=300)
    check("for this user" in out and "No ffmpeg here" in out, out[-800:])
    check(box.sh("test -f /home/agent/.local/share/meshvpn/virtualgl/lib/libvglfaker.so && test ! -e /usr/lib/libvglfaker.so "
                 "&& echo ok || echo no").strip() == "ok", "VirtualGL in the home, nowhere else")
    attach = "MESHVPN_DESKTOP_GPU=egl meshvpn desktop attach --session plain"
    env = f"MESHVPN_DESKTOP_BRIDGE='su agent -c \"{attach}\"'"
    box.sh(f"cd /tmp && ({env} meshvpn desktop box --no-browser --port 18094 > /tmp/desktop.out 2>&1 &)")
    out = wait(lambda: (lambda t: t if "#" in t else None)(box.sh("cat /tmp/desktop.out", ok=False).stdout), "viewer link", 10)
    token = out.split("#", 1)[1].split()[0]
    p = box.sh(f"python3 /usr/local/bin/desktop_client.py 18094 {token} gl", ok=False, timeout=180)
    sess = "/tmp/meshvpn-desktop-" + box.sh("id -u agent").strip()
    log = box.sh(f"tail -c 2000 {sess}/session.log", ok=False).stdout
    check(p.returncode == 0, f"gl: {p.stdout[-1500:]}{p.stderr[-500:]}\nsession log: {log}")
    check("VirtualGL on egl" in log, f"the session log: {log}")
    glx = wait(lambda: (lambda t: t if "renderer" in t else None)(box.sh("cat /tmp/glx", ok=False).stdout), "glxinfo", 15)
    check("VirtualGL" in glx, f"OpenGL through VirtualGL: {glx[:1500]}")


@test
def test_console(lab):
    """meshvpn console: node list, shells as tabs with each node's default user (or the one last used), desktop link."""
    net = lab.network("net")
    hub = lab.node("hub", [net])
    box = lab.node("box", [net], caps=False, cmd=["sleep", "infinity"])
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    hub.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    box.mv(f"join {invite(hub)} --name box --ssh-allow-all agent")
    box.up()
    wait(lambda: hub.online("box") and box.status().get("ssh_server") == "built-in", "box online with ssh")
    # root on hub has no ssh config: the console logs in as the user box announces (from
    # --ssh-allow-all agent), not as root.
    hub.sh("ssh-keygen -q -t ed25519 -N '' -f /root/.ssh/id_ed25519")
    check("agent" in box.mv("ssh default-user"), "box should announce agent")
    wait(lambda: (hub.peer("box") or {}).get("login_user") == "agent", "hub learns box's default user", 30)
    wait(lambda: hub.sh("ssh -o BatchMode=yes -o ConnectTimeout=5 agent@box.mesh true", ok=False).returncode == 0,
         "ssh from hub to box", 60)

    def console(steps, env="SSH_CONNECTION='10.9.9.9 50000 10.1.2.3 2222'"):
        quoted = " ".join("'" + s + "'" for s in steps)
        p = hub.sh(f"cd /root && {env} console_driver.py {quoted}", ok=False, timeout=120)
        check(p.returncode == 0, f"console: {p.stdout[-3000:]}{p.stderr[-500:]}")

    console([
        "expect:NODE", "expect:box",
        "key:down", "expect:log in as agent", "key:enter", "expect:agent@box",
        "send:echo MARK-$(hostname)\\r", "expect:MARK-box",
        # Pasted lines stay on the prompt until Enter; a program's copy reaches our terminal.
        "send:\\x1b[200~echo P1-$((1+1))\\necho P2-$((2+2))\\x1b[201~", "expect:P2-$((2+2))", "reject:P1-2",
        "send:\\r", "expect:P1-2", "expect:P2-4",
        "send:printf \"\\\\033]52;%s;SEk=\\\\a\" c\\r", "expect:]52;c;SEk=",
        # A key that is no command after Ctrl+B is typed.
        "send:\\x02#KEPT", "expect:#KEPT", "send:\\x03",
        "send:\\x020", "expect:shells as",   # Ctrl+B 0: back to the node list
        "send:\\x021", "send:exit\\r", "expect:session ended",
        "key:enter", "send:d", "expect:ssh -L 7880:127.0.0.1:7880 -p 2222 root@10.1.2.3",
    ])
    # Another account once (u), and the console remembers it for this node.
    box.sh("useradd -m -s /bin/bash other")
    box.mv("ssh allow everyone --as other")
    console(["expect:box", "key:down", "send:u", "send:\\x7f\\x7f\\x7f\\x7f\\x7fother\\r", "expect:other@box",
             "send:echo WHO-$(whoami)\\r", "expect:WHO-other", "send:exit\\r", "expect:session ended", "key:enter"])
    console(["expect:box", "key:down", "key:enter", "expect:other@box", "send:echo WHO-$(whoami)\\r", "expect:WHO-other"])


@test
def test_small_mtu(lab):
    """A path that drops big UDP datagrams (VPN, WSL2): detected, packets split, TCP and ssh still work."""
    net = lab.network("net")
    hub, a, b = (lab.node(n, [net]) for n in ("hub", "a", "b"))
    # b's network drops UDP datagrams of 1300 bytes and more (small probes still pass) - from
    # the start, like a notebook behind such a network.
    for chain, port in (("INPUT", "--dport"), ("OUTPUT", "--sport")):
        b.sh(f"iptables -A {chain} -p udp {port} 7870 -m length --length 1300:65535 -j DROP")
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    for n in (a, b):
        n.mv(f"join {invite(hub)} --name {n.name} --ssh-allow-all agent")
        n.up()
    wait(lambda: "direct UDP" in (a.peer("b") or {}).get("path", ""), "direct UDP path a-b")
    wait(lambda: "splitting" in a.peer("b")["path"], "a notices the small path to b", 30)
    try:
        wait(lambda: "splitting" in b.peer("a")["path"], "b notices it too (the data flows b -> a)", 30)
    except Failed:
        raise Failed(f"b never splits towards a: b sees {b.peer('a')}, a sees {a.peer('b')['path']}")
    b.sh("mkdir -p /srv && head -c 5000000 /dev/urandom > /srv/blob && (cd /srv && python3 -m http.server 8080 >/dev/null 2>&1 &)")
    time.sleep(1)
    want = b.sh("sha256sum /srv/blob | cut -c1-16").strip()
    got = a.sh("curl -s -m 60 http://b.mesh:8080/blob | sha256sum | cut -c1-16", ok=False).stdout.strip()
    check(got == want, f"5 MB over the small path: {got!r} != {want!r}")
    check("direct UDP" in a.peer("b")["path"], f"should still go direct: {a.peer('b')['path']}")
    a.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    wait(lambda: a.sh("su agent -c 'ssh -o BatchMode=yes -o ConnectTimeout=8 agent@b.mesh echo ok'", ok=False).stdout.strip() == "ok",
         "ssh (big key exchange) over the small path", 60)
    # A normal path is not split ...
    check("splitting" not in a.peer("hub")["path"], f"a-hub should carry full size: {a.peer('hub')['path']}")
    # ... until its network changes (e.g. a VPN comes up): noticed at the next check (60 s).
    for chain, port in (("INPUT", "--dport"), ("OUTPUT", "--sport")):
        hub.sh(f"iptables -A {chain} -p udp {port} 7870 -m length --length 1300:65535 -j DROP")
    wait(lambda: "splitting" in a.peer("hub")["path"], "a notices that the path to hub got small", 90)


@test
def test_small_mtu_lost_parts(lab):
    """Split datagrams that lost a part (lossy path) don't block that node's split datagrams for good."""
    net = lab.network("net")
    hub, b = (lab.node(n, [net]) for n in ("hub", "b"))
    for chain, port in (("INPUT", "--dport"), ("OUTPUT", "--sport")):
        b.sh(f"iptables -A {chain} -p udp {port} 7870 -m length --length 1300:65535 -j DROP")
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    b.mv(f"join {invite(hub)} --name b")
    b.up()
    wait(lambda: "splitting" in (hub.peer("b") or {}).get("path", ""), "hub splits towards b", 60)
    big = "ping -4 -c 3 -W 2 -s 1300 b.mesh"
    wait(lambda: hub.sh(big, ok=False).returncode == 0, "big pings over the split path", 30)
    # A ping of 1300 bytes is split in two; the second part (235 bytes as an IP packet) of
    # 60 of them gets lost.
    b.sh("iptables -I INPUT -p udp --dport 7870 -m length --length 235 -j DROP")
    hub.sh("ping -4 -c 60 -i 0.1 -W 1 -s 1300 b.mesh", ok=False)
    b.sh("iptables -D INPUT -p udp --dport 7870 -m length --length 235 -j DROP")
    time.sleep(3)
    p = hub.sh(big, ok=False)
    check(p.returncode == 0, f"big pings should get through again: {p.stdout[-300:]}")
    check("splitting" in hub.peer("b")["path"], f"still split: {hub.peer('b')['path']}")


@test
def test_autoupdate(lab):
    """meshvpn autoupdate: off by default, on for every network of the machine, and says why when
    GitHub can't be reached (a proxy that wants a login)."""
    net, (hub, a) = mesh(lab, ["hub", "a"])
    check(a.mvj("autoupdate") == {"auto_update": False}, "off by default")
    check(not a.status().get("auto_update"), "status: off")
    # No way out to the internet (a proxy nobody logged in at).
    a.sh("iptables -A OUTPUT -p tcp --dport 443 -j REJECT; iptables -A OUTPUT -p tcp --dport 80 -j REJECT")
    out = a.mv("autoupdate on")
    check("Automatic updates are on" in out and "No update now" in out and "proxy" in out, out)
    check(a.mvj("autoupdate") == {"auto_update": True}, "on")
    check("auto_update = true" in a.sh("cat /etc/meshvpn/config.toml"), "in the configuration")
    check(a.status().get("auto_update"), "status: on, without a restart")
    # The daemon's own first try (a minute after the start) says why it didn't update.
    wait(lambda: "GitHub could not be reached" in (a.status().get("update_problem") or ""), "the reason in status", 150)
    check("proxy" in a.mv("status"), "status tells about the proxy")
    a.mv("autoupdate off")
    check(not a.status().get("auto_update") and a.mvj("autoupdate") == {"auto_update": False}, "off again")


@test
def test_invite_used_late(lab):
    """A node admitted by a member that hadn't heard yet that another node used the invite first
    is dropped later - and told why, by name, also while it still has links."""
    net = lab.network("net")
    hub, a, b, c = (lab.node(n, [net]) for n in ("hub", "a", "b", "c"))
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    a.mv(f"join {invite(hub)} --name a --endpoint {a.c}:7870")
    a.up()
    wait(lambda: hub.online("a"), "a admitted")
    reused = invite(hub)
    ip = {n.name: n.net_ip(net) for n in (hub, a, b, c)}

    def cut(n, other):
        n.sh(f"iptables -A INPUT -s {ip[other]} -p tcp -j REJECT --reject-with tcp-reset; "
             f"iptables -A OUTPUT -d {ip[other]} -p tcp -j REJECT --reject-with tcp-reset; "
             f"iptables -A INPUT -s {ip[other]} -j DROP; iptables -A OUTPUT -d {ip[other]} -j DROP")

    # a hears nothing of b; c reaches only a.
    cut(a, "hub"), cut(a, "b"), cut(c, "hub"), cut(c, "b")
    b.mv(f"join {reused} --name b")
    b.up()
    wait(lambda: hub.online("b"), "b admitted by hub")
    time.sleep(1)
    c.mv(f"join {reused} --name c")
    c.sh(f"sed -i 's/{hub.c}:7870/{a.c}:7870/' /etc/meshvpn/config.toml")
    c.up()
    wait(lambda: a.online("c"), "c admitted by a, which hasn't heard of b", 60)
    a.sh("iptables -F")
    wait(lambda: "already been used by" in (c.status().get("turned_away") or ""), "c is told", 90)
    # By name, or by id where c never got b's record.
    told = c.status()["turned_away"]
    check(" by b " in told or b.status()["id"][:8] in told, f"who used the invite: {told}")
    wait(lambda: not a.online("c"), "a drops c", 120)
    log = a.log()
    check(any(f"used an invite that {w} used first" in log for w in ("b", b.status()["id"][:8])), "a logs why")
    # Turned away, c tries again only now and then (not many times a second).
    time.sleep(20)
    n = a.log().count("rejected connection from")
    time.sleep(20)
    check(a.log().count("rejected connection from") - n <= 8, "c keeps trying too often")


@test
def test_relay_over_udp(lab):
    """Nodes only UDP gets through to (TCP blocked) are relayed for over UDP, and get records over UDP:
    a reaches c through hub, and hears of its changes."""
    net, (hub, a, c) = mesh(lab, ["hub", "a", "c"])
    wait(lambda: "UDP" in (a.peer("c") or {}).get("path", ""), "a direct to c over UDP", 60)
    wait(lambda: "UDP" in (a.peer("hub") or {}).get("path", "") and "UDP" in (c.peer("hub") or {}).get("path", ""),
         "UDP paths to hub", 60)
    cip = c.ip()
    check(ping(a, cip), "a reaches c directly")
    # No TCP for a and c at all (resets, so the links end at once), and nothing between them.
    for n, other in ((a, c), (c, a)):
        for chain in ("INPUT", "OUTPUT"):
            for port in ("--dport", "--sport"):
                n.sh(f"iptables -A {chain} -p tcp {port} 7870 -j REJECT --reject-with tcp-reset")
        n.sh(f"iptables -A INPUT -s {other.net_ip(net)} -j DROP")
        n.sh(f"iptables -A OUTPUT -d {other.net_ip(net)} -j DROP")
    wait(lambda: (a.peer("c") or {}).get("path") == "relay via hub", "a reaches c through hub", 60)
    wait(lambda: ping(a, cip, 3), "pings through hub over UDP", 30)
    check("relay via hub" == (c.peer("a") or {}).get("path"), f"c's way back: {c.peer('a')}")
    # Big packets too (relay datagrams go in parts).
    p = a.sh(f"ping -4 -c 3 -W 2 -s 1400 {cip}", ok=False)
    check(p.returncode == 0, f"big pings through hub: {p.stdout[-300:]}")
    # A TCP connection over the mesh through the UDP relay.
    out = a.sh(f"timeout 10 bash -c 'exec 3<>/dev/tcp/{cip}/22; head -c 7 <&3'", ok=False).stdout
    check(out.startswith("SSH-2.0"), f"ssh banner through hub: {out!r}")
    # Records too: without any link, a and c still hear of each other's changes (over UDP via hub).
    c.mv("tag add gpu-box")
    wait(lambda: "gpu-box" in ((a.peer("c") or {}).get("tags") or []), "c's new tag reaches a without links", 60)
    # And they stay online for each other past the time a record from a link would keep them.
    time.sleep(100)
    check(a.online("c") and c.online("a"), f"still online: {a.peer('c')} {c.peer('a')}")
    check(ping(a, cip, 3), "still reachable")


@test
def test_container_install(lab):
    """meshvpn install in a container whose systemctl only says "Running in chroot, ignoring command"."""
    net, (hub,) = mesh(lab, ["hub"])
    box = lab.node("box", [net])
    box.sh("printf '#!/bin/sh\\necho \"Running in chroot, ignoring command \\047$1\\047\"\\n' > /usr/bin/systemctl && chmod 755 /usr/bin/systemctl")
    box.mv(f"join {invite(hub)} --name box")
    out = box.mv("install")
    check("in the background" in out and "entrypoint" in out, out)
    wait(lambda: hub.online("box"), "box online after install")
    out = box.mv("install")  # again: restarts it
    check("Stopped a meshvpn" in out, out)
    wait(lambda: hub.online("box"), "box online after reinstall")
    box.mv("uninstall")
    check(box.mv("status", ok=False).returncode == 3, "uninstall should stop it")


@test
def test_rootless(lab):
    """install.sh --user as a normal user: no root anywhere, background daemon, mesh in and out."""
    net = lab.network("net")
    hub = lab.node("hub", [net])
    box = lab.node("box", [net], caps=False, install=False, cmd=["sleep", "infinity"])  # no sshd at all
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    with tempfile.TemporaryDirectory() as d:
        run(["cp", BINARY, f"{d}/meshvpn"])
        name = "meshvpn-x86_64-unknown-linux-musl.tar.gz"
        run(["tar", "-czf", f"{d}/{name}", "-C", d, "./meshvpn"])
        digest = hashlib.sha256(open(f"{d}/{name}", "rb").read()).hexdigest()
        open(f"{d}/{name}.sha256", "w").write(f"{digest}  {name}\n")
        box.sh("mkdir -p /tmp/rel")
        for f in (name, f"{name}.sha256"):
            run(["docker", "cp", f"{d}/{f}", f"{box.c}:/tmp/rel/{f}"])
    run(["docker", "cp", INSTALL_SH, f"{box.c}:/tmp/install.sh"])
    box.sh("chmod -R a+rX /tmp/rel /tmp/install.sh")
    out = box.sh(f"MESHVPN_DOWNLOAD_URL=file:///tmp/rel sh /tmp/install.sh --user join {invite(hub)} --name box",
                 user="agent")
    check("Rootless install" in out and "running in the background" in out, out)
    check("A star on GitHub" in out, "no star reminder after a fresh install")
    check(box.sh("test -e /etc/meshvpn -o -e /usr/local/bin/meshvpn && echo root || echo clean").strip() == "clean",
          "a rootless install must not touch system paths")
    mv = "/home/agent/.local/bin/meshvpn"
    check(box.sh(f"{mv} status", user="agent", ok=False).returncode == 0, "status as the user")
    wait(lambda: hub.online("box"), "box online at hub")
    # Tab completion for the user, also without the bash-completion package.
    wait(lambda: "hub" in tab(box, f"{mv} exec h", user="agent", mv=mv), "completing node names (rootless)", 60)
    check(tab(box, f"{mv} ssh allow alice@h", user="agent", mv=mv) == ["alice@hub"], "completing user@node")
    st = json.loads(box.sh(f"{mv} --json status", user="agent"))
    check(st.get("socks"), "rootless node should run in userspace mode")
    # mesh -> services of the user, user -> mesh via SOCKS and ssh
    box.sh("mkdir -p ~/srv && echo hello-rootless > ~/srv/index.html && "
           "(cd ~/srv && python3 -m http.server 8080 >/dev/null 2>&1 &)", user="agent")
    hub.sh("mkdir -p /srv && echo hello-hub > /srv/index.html && (cd /srv && python3 -m http.server 8000 >/dev/null 2>&1 &)")
    wait(lambda: "hello-rootless" in hub.sh("curl -s -m5 http://box.mesh:8080/", ok=False).stdout,
         "http into the rootless node", 20)
    check("hello-hub" in box.sh("curl -s -m5 -x socks5h://127.0.0.1:1055 http://hub.mesh:8000/", user="agent"),
          "SOCKS out of the rootless node")
    o = "-o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=8"
    p = box.sh(f"ssh {o} nobody@hub.mesh true", user="agent", ok=False)
    check("Permission denied" in p.stderr, f"ssh to hub.mesh should reach its sshd: {p.stderr}")
    # the owner may do what used to need root; system changes still need root
    box.sh(f"{mv} rename box2", user="agent")
    wait(lambda: hub.online("box2"), "rename seen by hub", 30)
    # password-less logins without root: the built-in SSH server, as this user only
    hub.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    box.sh(f"{mv} ssh allow agent@hub --as agent", user="agent")
    box.sh(f"{mv} ssh allow agent@hub --as root", user="agent")
    o = "-o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=8"
    wait(lambda: hub.sh(f"ssh {o} agent@box2.mesh whoami", user="agent", ok=False).stdout.strip() == "agent",
         "login to the rootless node", 60)
    check(hub.sh(f"ssh {o} root@box2.mesh whoami", user="agent", ok=False).stdout.strip() != "root",
          "a rootless node must not log anyone in as root")
    doc = box.sh(f"{mv} doctor", user="agent", ok=False).stdout
    check("rootless install" in doc and "sudo" not in doc, doc)
    box.sh(f"{mv} uninstall", user="agent")
    check(box.sh(f"{mv} status", user="agent", ok=False).returncode == 3, "uninstall should stop it")
    check("meshvpn" not in box.sh("cat ~/.ssh/config 2>/dev/null; true", user="agent"), "ssh config block removed")
    box.sh(f"{mv} install", user="agent")
    wait(lambda: hub.online("box2"), "back after install", 30)


# =============================================================================================


def run_test(name, keep):
    lab = Lab(name)
    started = time.time()
    try:
        TESTS[name](lab)
        result = (name, True, "", time.time() - started)
    except Exception as e:  # noqa: BLE001
        detail = f"{e}" if isinstance(e, Failed) else traceback.format_exc()
        logs = ""
        for c in lab.containers:
            p = run(["docker", "exec", c, "sh", "-c", "tail -n 25 /var/log/meshvpn.log 2>/dev/null"], ok=False)
            if p.stdout.strip():
                logs += f"\n--- {c} meshvpn.log (tail)\n{p.stdout}"
        result = (name, False, detail + logs, time.time() - started)
    finally:
        if not keep:
            lab.cleanup()
    with print_lock:
        ok, detail, secs = result[1], result[2], result[3]
        print(f"{'PASS' if ok else 'FAIL'}  {name}  ({secs:.0f}s)", flush=True)
        if not ok:
            print("    " + detail.replace("\n", "\n    "), flush=True)
    return result


@test
def test_desktop_full(lab):
    """The one-file installer on a bare image: Xfce and Chromium with no package manager, then removed again."""
    check(FULL_RUN, "needs --desktop-full (build it with desktop/make-run.sh)")
    net = lab.network("net")
    hub = lab.node("hub", [net])
    box = lab.node("box", [net], caps=False, install=False, cmd=["sleep", "infinity"], image="debian:12-slim")
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    hub.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    run(["docker", "cp", FULL_RUN, f"{box.c}:/tmp/full.run"])
    # No apt-get update ran in this image: nothing could have come from a package manager.
    out = box.sh(f"sh /tmp/full.run join {invite(hub)} --name box --ssh-allow-all agent", timeout=600)
    check("with Xfce, MATE and Chromium" in out, out[-500:])
    box.sh("useradd -m agent")
    wait(lambda: hub.sh("su agent -c 'ssh -o BatchMode=yes -o ConnectTimeout=5 agent@box.mesh true'", ok=False).returncode == 0,
         "ssh from hub to box", 60)
    hub.sh("cd /home/agent && (meshvpn desktop box --no-browser --port 18082 > /tmp/desktop.out 2>&1 &)", user="agent")
    out = wait(lambda: (lambda t: t if "#" in t else None)(hub.sh("cat /tmp/desktop.out", ok=False).stdout), "viewer link", 10)
    token = out.split("#", 1)[1].split()[0]
    p = hub.sh(f"python3 /usr/local/bin/desktop_client.py 18082 {token} full", user="agent", ok=False, timeout=300)
    check(p.returncode == 0, f"packed desktop: {p.stdout[-2000:]}{p.stderr[-1000:]}"
          + box.sh("tail -30 /tmp/meshvpn-desktop-*/session.log", ok=False).stdout)
    check("dpkg" in box.sh("cat /tmp/full_typed", ok=False).stdout,
          "a terminal of the packed desktop runs this machine's own programs")
    log = box.sh("cat /tmp/meshvpn-desktop-*/session.log", ok=False).stdout
    check("using the built-in desktop" not in log, f"Xfce should have stayed up: {log[-1000:]}")
    # WebGL (web maps, 3D viewers) without a GPU: Chrome's own software renderer.
    page = ("data:text/html,<body><script>document.body.textContent="
            "document.createElement('canvas').getContext('webgl')?'WEBGL-YES':'WEBGL-NO'</script>")
    p = box.sh(f"cd /home/agent && su agent -s /bin/sh -c \"timeout 120 chromium --headless=new --dump-dom '{page}'\"",
               ok=False, timeout=180)
    check("WEBGL-YES" in p.stdout, f"no WebGL in the packed Chromium: {p.stdout[-300:]}{p.stderr[-800:]}")
    # The viewer's keys in a real browser: a paste is one key press, after the clipboard, and no key stays down.
    here = os.path.dirname(os.path.abspath(__file__))
    want = runpy.run_path(f"{here}/fixtures/viewer_keys.py")
    for kind in ("pc", "mac"):
        with tempfile.TemporaryDirectory() as tmp:
            run([sys.executable, f"{here}/fixtures/viewer_keys.py", f"{here}/../../src/desktop/viewer.html", f"{tmp}/keys.html", kind])
            run(["docker", "cp", f"{tmp}/keys.html", f"{box.c}:/tmp/keys-{kind}.html"])
        box.sh(f"chmod 644 /tmp/keys-{kind}.html")
        p = box.sh("cd /home/agent && su agent -s /bin/sh -c 'timeout 120 chromium --headless=new --virtual-time-budget=90000 "
                   f"--dump-dom file:///tmp/keys-{kind}.html'", ok=False, timeout=180)
        keys = re.search(r"<title>KEYS (.*) END</title>", p.stdout)
        check(keys and keys[1] == want[kind.upper()],
              f"{kind}: keys sent: {keys and keys[1]}\nexpected: {want[kind.upper()]}\n{p.stderr[-500:]}")
    # What the licences of what's inside ask for, and none of the patented codecs.
    box.sh("test -s /opt/meshvpn-desktop-full/README && test -s /opt/meshvpn-desktop-full/THIRD-PARTY-LICENSES.txt "
           "&& ls /opt/meshvpn-desktop-full/licenses | grep -q ^glibc")
    found = box.sh("ls /nix/store | grep -E -- '-(x264|x265|openh264|ffmpeg|gst-plugins-bad|gst-plugins-ugly|gst-libav|fdk-aac|faad2|libde265|ldacBT|libfreeaptx|gtk4)-' ; true")
    check(not found.strip(), f"should not be shipped: {found}")
    # An old browser gets a warning, and stops nothing.
    check("Chromium" in box.mv("doctor", ok=False).stdout and "security fixes" not in box.mv("doctor", ok=False).stdout, "doctor names the browser")
    box.sh("sed -i 's/^date=.*/date=1000/' /opt/meshvpn-desktop-full/browser")
    check("missed security fixes" in box.mv("doctor", ok=False).stdout, "doctor warns about an old browser")
    # Removing it leaves meshvpn, and nothing of the desktop.
    box.sh("cd /home/agent; su agent -s /bin/sh -c 'meshvpn desktop stop'", ok=False)
    box.sh("sh /tmp/full.run --uninstall")
    left = box.sh("ls /usr/local/bin; ls /nix /opt/meshvpn-desktop-full 2>&1", ok=False).stdout
    check("chromium" not in left and "xfce4" not in left and "store" not in left, f"left behind: {left}")
    check("meshvpn" in left, "meshvpn stays")


@test
def test_desktop_full_user(lab):
    """The one-file installer without root in a stock container: no namespaces, nothing outside the home but a link."""
    check(FULL_RUN, "needs --desktop-full (build it with desktop/make-run.sh)")
    net = lab.network("net")
    hub = lab.node("hub", [net])
    box = lab.node("box", [net], caps=False, install=False, cmd=["sleep", "infinity"], image="debian:12-slim")
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    hub.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    box.sh("useradd -m dev && useradd -m other")
    run(["docker", "cp", FULL_RUN, f"{box.c}:/tmp/full.run"])
    box.sh("chmod 644 /tmp/full.run")
    # What this is for: this container doesn't allow user namespaces.
    p = box.sh("unshare -Urm true", user="dev", ok=False)
    check(p.returncode != 0, "this test should run where user namespaces are not allowed")
    # A daemon whose PATH doesn't have ~/.local/bin, as is usual.
    home = "export HOME=/home/dev; "
    out = box.sh(home + f"sh /tmp/full.run join {invite(hub)} --name box", user="dev", timeout=600)
    check("with Xfce, MATE and Chromium" in out and "for this user alone" in out, out[-800:])
    check(box.sh("test -e /nix -o -e /usr/local/bin/meshvpn -o -e /opt/meshvpn-desktop-full && echo root || echo clean").strip() == "clean",
          "without root nothing goes in the system's places")
    mv = "/home/dev/.local/bin/meshvpn"
    prefix = box.sh("cat /home/dev/.local/share/meshvpn/desktop-full/prefix").strip()
    check(len(prefix) == len("/nix/store") and prefix.startswith("/tmp/mv"), prefix)
    box.sh(home + f"{mv} ssh allow agent@hub --as dev", user="dev")
    wait(lambda: hub.online("box"), "box online at hub")
    o = "-o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=8"
    wait(lambda: hub.sh(f"ssh {o} dev@box.mesh whoami", user="agent", ok=False).stdout.strip() == "dev",
         "login to the rootless node", 60)
    hub.sh("cd /home/agent && (meshvpn desktop box --user dev --no-browser --port 18083 > /tmp/desktop.out 2>&1 &)", user="agent")
    out = wait(lambda: (lambda t: t if "#" in t else None)(hub.sh("cat /tmp/desktop.out", ok=False).stdout), "viewer link", 30)
    token = out.split("#", 1)[1].split()[0]
    p = hub.sh(f"python3 /usr/local/bin/desktop_client.py 18083 {token} full", user="agent", ok=False, timeout=300)
    check(p.returncode == 0, f"packed desktop: {p.stdout[-2000:]}{p.stderr[-1000:]}"
          + box.sh("tail -30 /tmp/meshvpn-desktop-*/session.log", ok=False).stdout)
    check("dpkg" in box.sh("cat /tmp/full_typed", ok=False).stdout, "a terminal of this desktop runs the machine's programs")
    log = box.sh("cat /tmp/meshvpn-desktop-*/session.log", ok=False).stdout
    check("using the built-in desktop" not in log, f"Xfce should have stayed up: {log[-1000:]}")
    box.sh(home + f"{mv} desktop stop", user="dev", ok=False)
    # Licences and sources are as easy to find as with root.
    box.sh("cd /home/dev/.local/share/meshvpn/desktop-full/opt/meshvpn-desktop-full && test -s README "
           "&& test -s THIRD-PARTY-LICENSES.txt && ls licenses | grep -q ^glibc")
    # /tmp emptied: the link comes back. Someone else's link: refused, nothing of theirs runs.
    wrapper = "/home/dev/.local/bin/chromium --version"
    box.sh(f"rm -f {prefix}")
    box.sh(home + wrapper, user="dev")
    check(box.sh(f"stat -c %U {prefix}").strip() == "dev", "the link should be back")
    box.sh(f"rm -f {prefix}")
    box.sh(f"ln -s /home/other {prefix} && chown -h other {prefix}")
    p = box.sh(home + wrapper, user="dev", ok=False)
    check(p.returncode != 0 and "not ours" in p.stderr, f"someone else's link: {p.stdout}{p.stderr}")
    # Installing again gets out of the way of it.
    out = box.sh(home + "sh /tmp/full.run", user="dev", timeout=600)
    check("with Xfce, MATE and Chromium" in out, out[-500:])
    new = box.sh("cat /home/dev/.local/share/meshvpn/desktop-full/prefix").strip()
    check(new != prefix, "should have taken another name")
    box.sh(home + wrapper, user="dev")
    # A second user of the machine has their own.
    box.sh("export HOME=/home/other; sh /tmp/full.run", user="other", timeout=600)
    other = box.sh("cat /home/other/.local/share/meshvpn/desktop-full/prefix").strip()
    check(other != new, "two users, two links")
    # Removing it: the desktop goes, meshvpn stays, the other user's stays.
    box.sh(home + "sh /tmp/full.run --uninstall", user="dev")
    left = box.sh(f"ls /home/dev/.local/bin; ls /home/dev/.local/share/meshvpn; test -e {new} && echo LINK; true")
    check("xfce4" not in left and "chromium" not in left and "desktop-full" not in left and "LINK" not in left, f"left behind: {left}")
    check("meshvpn" in left, "meshvpn stays")
    box.sh("export HOME=/home/other; /home/other/.local/bin/chromium --version", user="other")


@test
def test_desktop_full_nameless(lab):
    """A container user that's only a number, not in /etc/passwd: installs, logs in, gets the desktop."""
    check(FULL_RUN, "needs --desktop-full (build it with desktop/make-run.sh)")
    net = lab.network("net")
    hub = lab.node("hub", [net])
    box = lab.node("box", [net], caps=False, install=False, cmd=["sleep", "infinity"], image="debian:12-slim")
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    hub.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    box.sh("mkdir /tmp/h; chown 54321:54321 /tmp/h")
    run(["docker", "cp", FULL_RUN, f"{box.c}:/tmp/full.run"])
    box.sh("chmod 644 /tmp/full.run")
    me = lambda c, **k: box.sh(f"setpriv --reuid=54321 --regid=54321 --clear-groups env HOME=/tmp/h sh -c '{c}'", **k)
    me(f"sh /tmp/full.run join {invite(hub)} --name box", timeout=600)
    wait(lambda: hub.online("box"), "box online at hub")
    me("/tmp/h/.local/bin/meshvpn ssh allow agent@hub --as 54321")
    o = "-o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=8"
    wait(lambda: hub.sh(f"ssh {o} 54321@box.mesh id -u", user="agent", ok=False).stdout.strip() == "54321",
         "login under the number", 60)
    # Allowed names don't help: no other user, no other number, no root.
    me("/tmp/h/.local/bin/meshvpn ssh allow agent@hub --as 54322")
    me("/tmp/h/.local/bin/meshvpn ssh allow agent@hub --as root")
    for name in ("54322", "root"):
        p = hub.sh(f"ssh {o} {name}@box.mesh id -u", user="agent", ok=False)
        check(p.returncode != 0, f"{name} should not log in: {p.stdout}")
    hub.sh("cd /home/agent && (meshvpn desktop box --user 54321 --no-browser --port 18085 > /tmp/desktop.out 2>&1 &)", user="agent")
    out = wait(lambda: (lambda t: t if "#" in t else None)(hub.sh("cat /tmp/desktop.out", ok=False).stdout), "viewer link", 30)
    token = out.split("#", 1)[1].split()[0]
    p = hub.sh(f"python3 /usr/local/bin/desktop_client.py 18085 {token} full", user="agent", ok=False, timeout=300)
    check(p.returncode == 0, f"packed desktop: {p.stdout[-2000:]}{p.stderr[-1000:]}"
          + box.sh("tail -30 /tmp/meshvpn-desktop-*/session.log", ok=False).stdout)
    check("dpkg" in box.sh("cat /tmp/full_typed", ok=False).stdout, "a terminal of this desktop runs the machine's programs")


@test
def test_desktop_full_mate(lab):
    """The one-file installer without root, MATE chosen: the default desktop is MATE, not Xfce."""
    check(FULL_RUN, "needs --desktop-full (build it with desktop/make-run.sh)")
    net = lab.network("net")
    hub = lab.node("hub", [net])
    box = lab.node("box", [net], caps=False, install=False, cmd=["sleep", "infinity"], image="debian:12-slim")
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    hub.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    box.sh("useradd -m dev")
    run(["docker", "cp", FULL_RUN, f"{box.c}:/tmp/full.run"])
    box.sh("chmod 644 /tmp/full.run")
    home = "export HOME=/home/dev; "
    out = box.sh(home + f"sh /tmp/full.run --desktop mate join {invite(hub)} --name box", user="dev", timeout=600)
    check("with Xfce, MATE and Chromium" in out, out[-800:])
    mv = "/home/dev/.local/bin/meshvpn"
    box.sh(home + f"{mv} ssh allow agent@hub --as dev", user="dev")
    wait(lambda: hub.online("box"), "box online at hub")
    o = "-o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=8"
    wait(lambda: hub.sh(f"ssh {o} dev@box.mesh whoami", user="agent", ok=False).stdout.strip() == "dev",
         "login to the rootless node", 60)
    # No --desktop here: the node's default, chosen when installing.
    hub.sh("cd /home/agent && (meshvpn desktop box --user dev --no-browser --port 18089 > /tmp/desktop.out 2>&1 &)", user="agent")
    out = wait(lambda: (lambda t: t if "#" in t else None)(hub.sh("cat /tmp/desktop.out", ok=False).stdout), "viewer link", 30)
    token = out.split("#", 1)[1].split()[0]
    p = hub.sh(f"python3 /usr/local/bin/desktop_client.py 18089 {token} full_mate", user="agent", ok=False, timeout=300)
    log = box.sh("cat /tmp/meshvpn-desktop-*/session.log", ok=False).stdout
    check(p.returncode == 0, f"packed MATE: {p.stdout[-2000:]}{p.stderr[-1000:]}{log[-1500:]}")
    check("dpkg" in box.sh("cat /tmp/full_typed", ok=False).stdout, "a terminal of this desktop runs the machine's programs")
    check("using the built-in desktop" not in log, f"MATE should have stayed up: {log[-1000:]}")
    # nixpkgs wraps them: .marco-wrapped (15 characters of it).
    procs = box.sh("cat /proc/[0-9]*/comm", ok=False).stdout
    check(".marco-wrapped" in procs and ".mate-panel-wra" in procs and "xfwm4" not in procs,
          f"MATE's window manager and panel: {procs.split()}")
    box.sh(home + f"{mv} desktop stop", user="dev", ok=False)
    # Removing it takes MATE's commands too.
    box.sh(home + "sh /tmp/full.run --uninstall", user="dev")
    left = box.sh("ls /home/dev/.local/bin").split()
    check(left == ["meshvpn"], f"left behind: {left}")


def full_user_session(hub, box, port, label):
    """A desktop on `box` as its user dev, opened from the hub, used and closed again."""
    o = "-o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=8"
    wait(lambda: hub.sh(f"ssh {o} dev@box.mesh whoami", user="agent", ok=False).stdout.strip() == "dev", f"{label}: login", 90)
    hub.sh(f"rm -f /tmp/desktop.out; cd /home/agent && (meshvpn desktop box --user dev --no-browser --port {port} > /tmp/desktop.out 2>&1 &)",
           user="agent")
    out = wait(lambda: (lambda t: t if "#" in t else None)(hub.sh("cat /tmp/desktop.out", ok=False).stdout), f"{label}: viewer link", 30)
    token = out.split("#", 1)[1].split()[0]
    p = hub.sh(f"python3 /usr/local/bin/desktop_client.py {port} {token} full", user="agent", ok=False, timeout=300)
    log = box.sh("tail -30 /tmp/meshvpn-desktop-*/session.log", ok=False).stdout
    check(p.returncode == 0, f"{label}: {p.stdout[-1500:]}{p.stderr[-800:]}{log}")
    check("dpkg" in box.sh("cat /tmp/full_typed", ok=False).stdout, f"{label}: a terminal runs the machine's programs")
    check("using the built-in desktop" not in log, f"{label}: Xfce should have stayed up: {log[-600:]}")
    box.sh("$HOME/.local/bin/meshvpn desktop stop", ok=False)


@test
def test_desktop_full_container(lab):
    """A non-root image: read-only root with the home on a volume, a restart, and the desktop built into an image."""
    check(FULL_RUN, "needs --desktop-full (build it with desktop/make-run.sh)")
    net = lab.network("net")
    hub = lab.node("hub", [net])
    hub.mv(f"init --name hub --endpoint {hub.c}:7870")
    hub.up()
    hub.sh("su agent -c 'ssh-keygen -q -t ed25519 -N \"\" -f ~/.ssh/id_ed25519'")
    base, baked, vol = f"{lab.prefix}-base", f"{lab.prefix}-baked", f"{lab.prefix}-home"

    def start(image, *extra):
        c = f"{lab.prefix}-box"
        run(["docker", "rm", "-f", c], ok=False)
        run(["docker", "run", "-d", "--name", c, "--hostname", "box", "--network", net, "-e", "MESHVPN_TEST_NOSTR_RELAYS=",
             *extra, image, "sleep", "infinity"])
        if c not in lab.containers:
            lab.containers.append(c)
        return Node(lab, "box", c)

    def up(box):
        run(["docker", "exec", "-d", box.c, "sh", "-c", "$HOME/.local/bin/meshvpn up >> /tmp/meshvpn.log 2>&1"])

    with tempfile.TemporaryDirectory(dir=os.path.dirname(FULL_RUN)) as d:
        os.link(FULL_RUN, f"{d}/full.run")
        open(f"{d}/Dockerfile", "w").write(
            "FROM debian:12-slim\nRUN useradd -m -u 1000 dev\nUSER dev\nENV HOME=/home/dev\n")
        run(["docker", "build", "-q", "-t", base, d], timeout=300)
        # What the README tells people to write.
        open(f"{d}/Dockerfile", "w").write(
            f"FROM {base}\nCOPY --chown=1000:1000 full.run /tmp/full.run\nRUN sh /tmp/full.run && rm -f /tmp/full.run\n")
        run(["docker", "build", "-q", "-t", baked, d], timeout=600)
    run(["docker", "volume", "create", vol])
    try:
        # Built into the image: /tmp is empty when it starts, and it joins only now.
        home = f"{vol}:/home/dev"
        box = start(baked, "--tmpfs", "/tmp", "-v", home)
        check(box.sh("id -u").strip() == "1000", "should run as the image's user")
        box.sh(f"$HOME/.local/bin/meshvpn join {invite(hub)} --name box")
        up(box)
        wait(lambda: hub.online("box"), "box online at hub")
        box.sh("$HOME/.local/bin/meshvpn ssh allow agent@hub --as dev")
        full_user_session(hub, box, 18086, "built into the image")
        # docker restart: started again by the entrypoint, as there's nothing else to do it.
        run(["docker", "restart", box.c])
        up(box)
        full_user_session(hub, box, 18087, "after a restart")
        # A new container, nothing writable but the home and /tmp: the same node.
        box = start(baked, "--read-only", "--tmpfs", "/tmp", "-v", home)
        up(box)
        full_user_session(hub, box, 18088, "read-only root, new container")
        nodes = [n["name"] for n in hub.mvj("nodes")]
        check(nodes.count("box") == 1, f"the same node, not a second one: {nodes}")
    finally:
        run(["docker", "rm", "-f", f"{lab.prefix}-box"], ok=False)
        run(["docker", "volume", "rm", vol], ok=False)
        run(["docker", "rmi", "-f", baked, base], ok=False)



@test
def test_desktop_stuck(lab):
    """A desktop session with a program hung in the kernel is stopped; the next one says why (and skips the GPU)."""
    check(DESKTOP_BUNDLE, "needs --desktop-bundle (build it with desktop/build-bundle.sh)")
    net = lab.network("net")
    box = lab.node("box", [net], caps=False, cmd=["sleep", "infinity"])
    run(["docker", "cp", DESKTOP_BUNDLE, f"{box.c}:/tmp/desktop.tar.gz"])
    box.sh("chmod 644 /tmp/desktop.tar.gz")
    check("installed" in box.mv("desktop setup --from /tmp/desktop.tar.gz", user="agent"), "desktop setup")
    # A program stuck in the kernel (state D), as one in a GPU driver that stopped answering:
    # a vfork whose child doesn't go on.
    box.sh("cat > /tmp/hang.py <<'EOF'\n"
           "import ctypes\n"
           "libc = ctypes.CDLL(None)\n"
           "if libc.vfork() == 0:\n"
           "    libc.sleep(3600)\n"
           "    libc._exit(0)\n"
           "EOF")
    # Attaches like a browser's connection does; launches the hanging program, then reads what
    # the session sends until it ends (or the time is up).
    box.sh("cat > /tmp/attach.py <<'EOF'\n"
           "import subprocess, struct, sys, time, select\n"
           "p = subprocess.Popen(['meshvpn', 'desktop', 'attach', '--session', 'plain'], stdin=subprocess.PIPE, stdout=subprocess.PIPE)\n"
           "if sys.argv[1] == 'launch':\n"
           "    cmd = b'python3 /tmp/hang.py'\n"
           "    p.stdin.write(bytes([107]) + struct.pack('<I', len(cmd)) + cmd); p.stdin.flush()\n"
           "buf, notices, end = b'', [], time.time() + float(sys.argv[2])\n"
           "while time.time() < end:\n"
           "    r, _, _ = select.select([p.stdout], [], [], 1)\n"
           "    if not r: continue\n"
           "    d = p.stdout.read1(65536)\n"
           "    if not d: break\n"
           "    buf += d\n"
           "    while len(buf) >= 5 and len(buf) >= 5 + struct.unpack('<I', buf[1:5])[0]:\n"
           "        n = struct.unpack('<I', buf[1:5])[0]\n"
           "        if buf[0] == 8: notices.append(buf[5:5 + n].decode())\n"
           "        buf = buf[5 + n:]\n"
           "print('ENDED' if time.time() < end else 'RUNNING')\n"
           "for n in notices: print('NOTICE', n)\n"
           "EOF")
    t0 = time.time()
    out = box.sh("cd ~ && python3 /tmp/attach.py launch 150 2>&1", user="agent", timeout=200)
    took = time.time() - t0
    log = box.sh("cat /tmp/meshvpn-desktop-*/session.log", ok=False).stdout
    check("ENDED" in out, f"the stuck session should have been stopped: {out} {log[-1500:]}")
    check(60 < took < 120, f"stopped after a minute or so, not {took:.0f} s: {out} {log[-1500:]}")
    log = box.sh("cat /tmp/meshvpn-desktop-*/session.log", ok=False).stdout
    check("the desktop session is stuck" in log and "python3" in log, f"the log says why: {log[-1500:]}")
    # Gone, or dead and not yet collected (the container's first process collects nothing).
    alive = "ps -eo stat=,args= | grep -v '^Z' | grep -v grep | grep -E "
    wait(lambda: box.sh(alive + "'Xvfb'", ok=False).returncode != 0, "Xvfb gone with the session", 10)
    wait(lambda: box.sh(alive + "'hang.py'", ok=False).returncode != 0, "the hung program gone too", 10)
    # The next session starts, and its first browser hears why the last one was stopped.
    out = box.sh("cd ~ && python3 /tmp/attach.py look 8", user="agent", timeout=60)
    check("RUNNING" in out and "was stuck and was stopped" in out and "hung in the kernel" in out,
          f"the next session should say why: {out}")
    out = box.sh("cd ~ && python3 /tmp/attach.py look 3", user="agent", timeout=60)
    check("was stuck" not in out, f"said once: {out}")
    check("ended" in box.mv("desktop stop", user="agent"), "desktop stop")


def main():
    global BINARY, DESKTOP_BUNDLE, FULL_RUN, MOBILE_DEMO
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--binary", required=True, help="static meshvpn binary to test")
    ap.add_argument("--desktop-bundle", help="meshvpn-desktop-<arch>.tar.gz (desktop/build-bundle.sh) for the desktop test")
    ap.add_argument("--desktop-full", help="meshvpn-full-<arch>.run (desktop/make-run.sh), adds the desktop_full tests")
    ap.add_argument("--mobile-demo", help="static meshvpn-mobile-demo (mobile/), adds the mobile test")
    ap.add_argument("-j", "--jobs", type=int, default=3, help="tests in parallel")
    ap.add_argument("--keep", action="store_true", help="keep containers of failed tests for debugging")
    ap.add_argument("--list", action="store_true")
    ap.add_argument("tests", nargs="*")
    a = ap.parse_args()
    if a.list:
        for n, f in TESTS.items():
            print(f"{n:18} {f.__doc__.strip()}")
        return 0
    BINARY = os.path.abspath(a.binary)
    DESKTOP_BUNDLE = a.desktop_bundle and os.path.abspath(a.desktop_bundle)
    FULL_RUN = a.desktop_full and os.path.abspath(a.desktop_full)
    MOBILE_DEMO = a.mobile_demo and os.path.abspath(a.mobile_demo)
    names = a.tests or [n for n in TESTS if (not n.startswith("desktop_full") or FULL_RUN)
                        and (n not in ("mobile", "mobile_idle") or MOBILE_DEMO) and n not in ("mobile_idle", "fetch_speed")]
    unknown = [n for n in names if n not in TESTS]
    if unknown:
        print(f"unknown tests: {unknown}; see --list")
        return 2
    print(f"building the test image ({IMAGE})...", flush=True)
    run(["docker", "build", "-q", "-t", IMAGE, HERE], timeout=900)
    started = time.time()
    with concurrent.futures.ThreadPoolExecutor(max_workers=a.jobs) as ex:
        results = list(ex.map(lambda n: run_test(n, a.keep), names))
    failed = [r[0] for r in results if not r[1]]
    print(f"\n{len(results) - len(failed)}/{len(results)} passed in {time.time() - started:.0f}s"
          + (f"; failed: {', '.join(failed)}" if failed else ""))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())

