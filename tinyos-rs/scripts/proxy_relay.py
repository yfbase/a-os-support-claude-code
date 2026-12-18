#!/usr/bin/env python3
"""Small HTTP CONNECT relay with hedged retries for flaky local proxies.

TinyOS's guest network reaches the host loopback through QEMU slirp at 10.0.2.2.
When the host proxy occasionally accepts an HTTP CONNECT + TLS ClientHello and
then stalls without forwarding any upstream bytes, Claude Code's 10s startup
connectivity check fails.  This relay sits on 127.0.0.1, forwards CONNECT
tunnels to the real host proxy, and when an upstream sends nothing for the
client's first flight (typically a TLS ClientHello), opens additional CONNECT
tunnels carrying the same buffered bytes in parallel.  The first tunnel to
answer wins; slow-but-working tunnels stay alive, so retries never discard a
response that was merely late.
"""
import argparse
import base64
import select
import signal
import socket
import sys
import threading
import time
from urllib.parse import urlparse

HEDGE_DELAY_INITIAL = 0.8
HEDGE_DELAY = 0.35
MAX_TUNNEL_ATTEMPTS = 20
CONNECT_TIMEOUT = 1.0
HEADER_TIMEOUT = 4.0
MAX_HEADER = 65536
NO_PROXY_KEYS = {"NO_PROXY", "no_proxy"}
CONN_COUNTER = 0


def log(msg):
    if VERBOSE:
        sys.stderr.write("[proxy-relay %.3f] %s\n" % (time.monotonic(), msg))
        sys.stderr.flush()


def parse_upstream(url):
    if "://" not in url:
        url = "http://" + url
    u = urlparse(url)
    if u.scheme not in ("http", "https"):
        raise ValueError("unsupported upstream proxy scheme: %s" % u.scheme)
    if not u.hostname:
        raise ValueError("missing upstream proxy host")
    port = u.port or (443 if u.scheme == "https" else 80)
    auth = None
    if u.username is not None:
        user = u.username
        pwd = u.password or ""
        token = base64.b64encode(("%s:%s" % (user, pwd)).encode()).decode()
        auth = "Basic " + token
    return u.scheme, u.hostname, port, auth


def recv_until(sock, marker, limit, timeout):
    data = bytearray()
    deadline = time.monotonic() + timeout
    while True:
        if marker in data:
            return bytes(data)
        if len(data) > limit:
            return bytes(data)
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return bytes(data)
        r, _, _ = select.select([sock], [], [], remaining)
        if not r:
            return bytes(data)
        chunk = sock.recv(4096)
        if not chunk:
            return bytes(data)
        data += chunk


def open_tunnel(proxy, target):
    scheme, host, port, auth = proxy
    s = socket.create_connection((host, port), timeout=CONNECT_TIMEOUT)
    s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    try:
        lines = [
            "CONNECT %s HTTP/1.1" % target,
            "Host: %s" % target,
            "Proxy-Connection: Keep-Alive",
        ]
        if auth:
            lines.append("Proxy-Authorization: %s" % auth)
        req = ("\r\n".join(lines) + "\r\n\r\n").encode()
        s.sendall(req)
        resp = recv_until(s, b"\r\n\r\n", MAX_HEADER, CONNECT_TIMEOUT)
        first = resp.split(b"\r\n", 1)[0]
        if b" 200" not in first:
            s.close()
            return None
        return s
    except Exception:
        try:
            s.close()
        except Exception:
            pass
        return None


def tunnel(a, b):
    a.setblocking(False)
    b.setblocking(False)
    try:
        while True:
            r, _, _ = select.select([a, b], [], [])
            if not r:
                continue
            for s in r:
                other = b if s is a else a
                try:
                    data = s.recv(65536)
                except BlockingIOError:
                    continue
                if not data:
                    return
                try:
                    other.setblocking(True)
                    other.sendall(data)
                    other.setblocking(False)
                except Exception:
                    return
    finally:
        try:
            a.setblocking(True)
            b.setblocking(True)
        except Exception:
            pass


def handle_connect(client, target, proxy, extra, cid=0):
    """Proxy a CONNECT tunnel, hedging stalled upstreams with fresh tunnels.

    The client gets its 200 immediately and sends its first flight (normally a
    TLS ClientHello).  If no upstream sends anything back within HEDGE_DELAY,
    another CONNECT tunnel is opened to the same target carrying the same
    buffered bytes while earlier tunnels stay open; the first one to answer
    wins and the rest are closed.  Slow-but-working tunnels therefore still
    complete, and stalled tunnels no longer eat the client's whole timeout.
    """
    pending = bytearray(extra)
    try:
        client.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
    except Exception:
        return
    start = time.monotonic()
    next_attempt = start
    attempts = 0
    # list of [sock, attempt_no]
    upstreams = []
    try:
        while True:
            now = time.monotonic()
            if now >= next_attempt and attempts < MAX_TUNNEL_ATTEMPTS:
                attempts += 1
                open_start = time.monotonic()
                up = open_tunnel(proxy, target)
                if up is None:
                    log("#%d CONNECT %s attempt %d failed at proxy (%.2fs)"
                        % (cid, target, attempts, time.monotonic() - open_start))
                    # Try again promptly after a failed CONNECT handshake.
                    next_attempt = time.monotonic() + 0.05
                    continue
                log("#%d CONNECT %s attempt %d opened (%.2fs)"
                    % (cid, target, attempts, time.monotonic() - open_start))
                if pending:
                    log("#%d sending %d buffered bytes on attempt %d"
                        % (cid, len(pending), attempts))
                    try:
                        up.sendall(bytes(pending))
                    except Exception:
                        up.close()
                        next_attempt = time.monotonic() + 0.05
                        continue
                upstreams.append(up)
                delay = HEDGE_DELAY_INITIAL if attempts == 1 else HEDGE_DELAY
                next_attempt = time.monotonic() + delay

            if not upstreams and attempts >= MAX_TUNNEL_ATTEMPTS:
                return
            watch = [client] + upstreams
            if attempts < MAX_TUNNEL_ATTEMPTS:
                wait = max(0.0, next_attempt - time.monotonic())
            else:
                wait = None
            try:
                r, _, _ = select.select(watch, [], [], wait)
            except Exception:
                return
            if client in r:
                try:
                    data = client.recv(65536)
                except Exception:
                    data = b""
                if not data:
                    log("#%d client closed" % cid)
                    return
                log("#%d client->upstream %d bytes (pending=%d)"
                    % (cid, len(data), len(pending) + len(data)))
                pending += data
                alive = []
                for up in upstreams:
                    try:
                        up.sendall(data)
                        alive.append(up)
                    except Exception:
                        try:
                            up.close()
                        except Exception:
                            pass
                upstreams = alive
            for up in list(upstreams):
                if up not in r:
                    continue
                try:
                    data = up.recv(65536)
                except Exception:
                    data = b""
                if not data:
                    try:
                        up.close()
                    except Exception:
                        pass
                    upstreams.remove(up)
                    continue
                log("#%d upstream answer after %.2fs (%d bytes)"
                    % (cid, time.monotonic() - start, len(data)))
                for other in upstreams:
                    if other is not up:
                        try:
                            other.close()
                        except Exception:
                            pass
                upstreams = []
                try:
                    client.sendall(data)
                except Exception:
                    return
                tunnel(client, up)
                up.close()
                return
    finally:
        for up in upstreams:
            try:
                up.close()
            except Exception:
                pass


def handle_plain(client, initial, proxy):
    scheme, host, port, auth = proxy
    upstream = None
    try:
        upstream = socket.create_connection((host, port), timeout=CONNECT_TIMEOUT)
        upstream.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        upstream.sendall(initial)
        tunnel(client, upstream)
    except Exception:
        pass
    finally:
        if upstream:
            try:
                upstream.close()
            except Exception:
                pass


def handle_client(client, proxy):
    global CONN_COUNTER
    CONN_COUNTER += 1
    cid = CONN_COUNTER
    try:
        client.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        client.settimeout(HEADER_TIMEOUT)
        head = recv_until(client, b"\r\n\r\n", MAX_HEADER, HEADER_TIMEOUT)
        if b"\r\n\r\n" not in head:
            return
        idx = head.find(b"\r\n\r\n") + 4
        header = head[:idx]
        extra = head[idx:]
        first = header.split(b"\r\n", 1)[0].decode("latin1", "replace")
        parts = first.split()
        if len(parts) < 2:
            return
        method, target = parts[0], parts[1]
        log("#%d request %s %s extra=%d" % (cid, method, target, len(extra)))
        if method == "CONNECT":
            handle_connect(client, target, proxy, extra, cid)
        else:
            handle_plain(client, header + extra, proxy)
    except Exception as e:
        log("#%d handler error: %r" % (cid, e))
    finally:
        log("#%d done" % cid)
        try:
            client.close()
        except Exception:
            pass


def main():
    global VERBOSE
    ap = argparse.ArgumentParser()
    ap.add_argument("--listen", default="127.0.0.1:17897")
    ap.add_argument("--upstream", required=True)
    ap.add_argument("--verbose", action="store_true")
    args = ap.parse_args()
    VERBOSE = args.verbose
    proxy = parse_upstream(args.upstream)
    if ":" in args.listen:
        host, port_s = args.listen.rsplit(":", 1)
        port = int(port_s)
    else:
        host, port = "127.0.0.1", int(args.listen)
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind((host, port))
    srv.listen(64)

    def stop(_sig, _frame):
        try:
            srv.close()
        except Exception:
            pass
        sys.exit(0)

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    while True:
        try:
            client, _addr = srv.accept()
        except OSError:
            break
        t = threading.Thread(target=handle_client, args=(client, proxy), daemon=True)
        t.start()


VERBOSE = False
if __name__ == "__main__":
    main()
