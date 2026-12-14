#!/usr/bin/python3 -I
"""What the VMs of one bridge may reach, turned into Incus ACL rules and the site proxy's config.

  check <group>            rules (JSON, stdin) -> the same, tidied; or exits with what is wrong
  plan <group>             rules (stdin) -> what the bridge's Incus settings must be
  adds-only <old> <new>    exit 0 if <new> takes nothing away that <old> allowed
  proxy <group>=<rules>...  HAProxy config for the bridges in "only" mode; nothing if there are none
  refused <group>          names the proxy turned away lately, from its socket

Rules: {"mode": "internet" | "only", "allow": [{"to", "port", "proto", "note"}]}
  internet  the whole internet, and no private address but the listed ones
  only      nothing but what is listed: addresses, and sites by name (ports 80 and 443)
"""
import ipaddress
import json
import re
import socket
import sys

# Each bridge has its own proxy address, so one can't use what another is allowed. They are from
# the range for benchmarks (RFC 2544): never on the internet, and not private, which the bridges'
# ACL would refuse.
PROXY = {"jobs": "198.18.0.1", "gpu": "198.18.0.2", "sandbox": "198.18.0.3"}
PRIVATE = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "169.254.0.0/16", "100.64.0.0/10"]
NEVER = ["0.0.0.0/8", "127.0.0.0/8", "198.18.0.0/15", "224.0.0.0/3"]
SITE = re.compile(r"(\*\.)?([a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z][a-z0-9-]*[a-z0-9]")
net = ipaddress.ip_network


class Bad(Exception):
    pass


def ports(text):
    """"80,8000-8010" -> merged [(80, 80), (8000, 8010)]; "" is every port."""
    out = []
    for part in filter(None, re.split(r"[\s,]+", text)):
        m = re.fullmatch(r"(\d{1,5})(?:-(\d{1,5}))?", part)
        a = int(m[1]) if m else 0
        b = int(m[2] or a) if m else 0
        if not 1 <= a <= b <= 65535:
            raise Bad(f"{part!r} is not a port or a range of ports")
        out.append((a, b))
    merged = []
    for a, b in sorted(out):
        if merged and a <= merged[-1][1] + 1:
            merged[-1] = (merged[-1][0], max(b, merged[-1][1]))
        else:
            merged.append((a, b))
    return merged


def show(ranges):
    return ",".join(str(a) if a == b else f"{a}-{b}" for a, b in ranges)


def others(ranges):
    out, at = [], 1
    for a, b in ranges:
        if a > at:
            out.append((at, a - 1))
        at = b + 1
    return out + ([(at, 65535)] if at <= 65535 else [])


def is_site(to):
    return re.search(r"[a-z]", to) is not None


def check(rules):
    if not isinstance(rules, dict) or rules.get("mode") not in ("internet", "only"):
        raise Bad("the mode is internet or only")
    allow = rules.get("allow", [])
    if not isinstance(allow, list) or len(allow) > 100:
        raise Bad("at most 100 places can be listed")
    out = []
    for entry in allow:
        if not isinstance(entry, dict):
            raise Bad("each place is an object")
        text = {k: entry.get(k, "") for k in ("to", "port", "proto", "note")}
        if not all(isinstance(v, str) for v in text.values()):
            raise Bad("each place is described in text")
        to = text["to"].strip().lower().rstrip(".")
        note = re.sub(r"[\x00-\x1f\x7f]", " ", text["note"]).strip()[:60]
        if is_site(to):
            if rules["mode"] == "internet":
                raise Bad(f"{to}: sites are already allowed; list addresses on your network")
            if len(to) > 253 or not SITE.fullmatch(to):
                raise Bad(f"{to[:80]!r} is not a site name, such as github.com or *.github.com")
            if text["port"].strip():
                raise Bad(f"{to}: sites are allowed on ports 80 and 443; for another port, list an address")
            new = {"to": to, "port": "", "proto": ""}
        else:
            try:
                where = net(to, strict=False)
            except ValueError:
                raise Bad(f"{to[:80]!r} is not an address or a site name") from None
            if where.version != 4:
                raise Bad(f"{to}: the VMs only use IPv4")
            if where.prefixlen < 8 or any(where.overlaps(net(n)) for n in NEVER):
                raise Bad(f"{to} can't be listed")
            if rules["mode"] == "internet" and not any(where.subnet_of(net(n)) for n in PRIVATE):
                raise Bad(f"{to} is on the internet, which is already allowed")
            ranges = ports(text["port"])
            proto = text["proto"] or ("tcp" if ranges else "")
            if proto not in ("", "tcp", "udp") or (proto and not ranges):
                raise Bad(f"{to}: give ports with tcp or udp, or neither for everything")
            to = str(where.network_address) if where.prefixlen == 32 else str(where)
            new = {"to": to, "port": show(ranges), "proto": proto}
        if any(all(new[k] == o[k] for k in new) for o in out):
            continue
        out.append({**new, "note": note})
    return {"mode": rules["mode"], "allow": out}


def listed(nets):
    nets = ipaddress.collapse_addresses(nets)
    return ",".join(str(n.network_address) if n.prefixlen == 32 else str(n) for n in nets)


def without(nets, holes):
    for hole in holes:
        kept = []
        for n in nets:
            if hole.supernet_of(n):
                continue
            kept.extend(n.address_exclude(hole) if n.supernet_of(hole) else [n])
        nets = kept
    return nets


def plan(rules, group):
    """Incus sorts ACL rules by action, reject before allow, whatever their order. So "internet"
    consists of rejects only, with holes cut in them, and "only" of allows only."""
    hosts = [e for e in rules["allow"] if not is_site(e["to"])]
    if rules["mode"] == "only":
        egress = [{"destination": f"{PROXY[group]}/32", "protocol": "tcp", "destination_port": "80,443"}]
        for e in hosts:
            rule = {"destination": str(net(e["to"]))}
            if e["port"]:
                rule.update(protocol=e["proto"], destination_port=e["port"])
            egress.append(rule)
        # Every name leads to the proxy, which sees what is asked for; no query leaves the host.
        dns = f"no-resolv\naddress=/#/{PROXY[group]}"
        return {"shared": False, "default": "reject", "dns": dns,
                "egress": [{"action": "allow", **r, "state": "enabled"} for r in egress]}
    if not hosts:
        return {"shared": True, "default": "allow", "dns": "", "egress": []}
    places = sorted({net(e["to"]) for e in hosts}, key=lambda n: -n.prefixlen)
    egress = [{"destination": listed(without([net(n) for n in PRIVATE], places))}]
    for place in places:
        inside = [p for p in places if p != place and p.subnet_of(place)]
        region = listed(without([place], inside))
        here = [e for e in hosts if place.subnet_of(net(e["to"]))]
        if not region or any(not e["port"] for e in here):
            continue
        for proto in ("tcp", "udp"):
            shut = others(ports(",".join(e["port"] for e in here if e["proto"] == proto)))
            if shut:
                egress.append({"destination": region, "protocol": proto, "destination_port": show(shut)})
        egress.append({"destination": region, "protocol": "icmp4"})
    return {"shared": False, "default": "allow", "dns": "",
            "egress": [{"action": "reject", **r, "state": "enabled"} for r in egress]}


def adds_only(old, new):
    bare = lambda rules: {(e["to"], e["port"], e["proto"]) for e in rules["allow"]}
    return old["mode"] == new["mode"] and bare(old) <= bare(new)


HEAD = """# Written by console-helper.sh; changes here are lost.
global
    maxconn 2000
    hard-stop-after 12h
    stats socket /run/gh-console-proxy/stats.sock mode 600 level operator
defaults
    timeout connect 10s
    timeout client 1h
    timeout server 1h
    timeout tunnel 12h
    timeout http-request 15s
    timeout http-keep-alive 15s
    maxconn 600
resolvers host
    parse-resolv-conf
    resolve_retries 3
    timeout resolve 1s
    timeout retry 1s
    accepted_payload_size 4096
    hold valid 30s
"""
FRONT = """
# Connections are passed on as they are: nothing is decrypted. The proxy looks the name up itself, so
# a VM can't name an allowed site and have another address contacted.
backend {g}_refused
    stick-table type string len 100 size 200 expire 12h store gpc0
frontend {g}_tls
    mode tcp
    bind {ip}:443
    tcp-request inspect-delay 5s
{tls}    tcp-request content set-var(txn.name) req.ssl_sni,lower
    tcp-request content track-sc0 var(txn.name) table {g}_refused if {{ req.ssl_sni -m found }} !ok
    tcp-request content reject if {{ req.ssl_hello_type 1 }} !ok
    tcp-request content do-resolve(txn.ip,host,ipv4) var(txn.name) if ok
    tcp-request content reject if ok !{{ var(txn.ip) -m found }}
    tcp-request content reject if ok {{ var(txn.ip) -m ip {private} }}
    tcp-request content set-dst var(txn.ip) if ok
    tcp-request content accept if ok
    tcp-request content reject
    default_backend out_tls
frontend {g}_http
    mode http
    bind {ip}:80
    http-request set-var(txn.name) req.hdr(host),host_only,lower
{http}    http-request track-sc0 var(txn.name) table {g}_refused if !ok
    http-request deny unless ok
    http-request do-resolve(txn.ip,host,ipv4) var(txn.name)
    http-request deny deny_status 502 if !{{ var(txn.ip) -m found }}
    http-request deny if {{ var(txn.ip) -m ip {private} }}
    http-request set-dst var(txn.ip)
    default_backend out_http
"""
BACK = """
backend out_tls
    mode tcp
    server site 0.0.0.0:443
backend out_http
    mode http
    server site 0.0.0.0:80
"""


def proxy(files):
    fronts = []
    for group, rules in files:
        if rules["mode"] != "only":
            continue
        sites = [e["to"] for e in rules["allow"] if is_site(e["to"])]
        exact = [s for s in sites if not s.startswith("*.")]
        under = [s[1:] for s in sites if s.startswith("*.")]

        def acl(fetch):
            lines = [f"    acl ok {fetch} -m str {s}\n" for s in exact]
            lines += [f"    acl ok {fetch} -m end {s}\n" for s in under]
            return "".join(lines) or "    acl ok always_false\n"

        fronts.append(FRONT.format(g=group, ip=PROXY[group], private=" ".join(PRIVATE + NEVER),
                                   tls=acl("req.ssl_sni,lower"), http=acl("var(txn.name)")))
    return HEAD + "".join(fronts) + BACK if fronts else ""


def refused(group, path="/run/gh-console-proxy/stats.sock"):
    with socket.socket(socket.AF_UNIX) as s:
        s.settimeout(2)
        s.connect(path)
        s.sendall(f"show table {group}_refused\n".encode())
        data = b""
        while chunk := s.recv(65536):
            data += chunk
    found = re.findall(r"key=(\S+) .*?exp=(\d+)", data.decode("ascii", "replace"))
    names = [(int(left), name) for name, left in found if SITE.fullmatch(name)]
    return [name for _, name in sorted(names, reverse=True)[:20]]


def main(what, *args):
    if what == "check":
        print(json.dumps(check(json.loads(sys.stdin.read(65536)))))
    elif what == "plan":
        print(json.dumps(plan(check(json.load(sys.stdin)), args[0])))
    elif what == "adds-only":
        sys.exit(0 if adds_only(*(check(json.loads(a)) for a in args)) else 1)
    elif what == "proxy":
        print(proxy([(g, check(json.loads(r))) for g, r in (a.split("=", 1) for a in args)]), end="")
    elif what == "refused":
        print(json.dumps(refused(args[0])))
    else:
        raise Bad("unknown command")


try:
    main(*sys.argv[1:])
except Bad as e:
    sys.exit(str(e))
except ValueError:
    sys.exit("the rules are not readable")
