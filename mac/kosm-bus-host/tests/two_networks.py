# SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
"""Two networks for net_reach_linux.rs, in namespaces of their own: a VPN's and the normal one.

Run as `unshare -Urn python3 two_networks.py HELPER ARGUMENTS`. This namespace has vpn0, which leads
to 10.9.0.2 and fd09::2, and wan0, which has the default routes. A peer in a second namespace is at
the far end of both, answers on both, and is also 9.9.9.9, an address on the internet. It says what arrives where:
`seen vpn1 udp`, `seen wan1 arp`. The helper runs in this namespace. After `ready`, commands come on
stdin, and each is answered with a line that starts with `did`.
"""

import ctypes
import fcntl
import os
import socket
import struct
import subprocess
import sys
import threading
import time

NEW_LINK, DELETE_LINK, NEW_ADDRESS, NEW_ROUTE = 16, 17, 20, 24
REQUEST, ACK, EXCLUSIVE, CREATE = 0x1, 0x4, 0x200, 0x400
CLONE_NEWNET = 0x40000000
BIND_TO_INDEX = 62
GET_FLAGS, RUNNING = 0x8913, 0x40
KINDS = {1: "icmp", 6: "tcp", 17: "udp"}


def say(line):
    os.write(1, (line + "\n").encode())


def attribute(kind, data):
    if isinstance(data, str):
        data = data.encode() + b"\0"
    return struct.pack("HH", 4 + len(data), kind) + data + b"\0" * (-len(data) % 4)


def netlink(kind, flags, body):
    with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, 0) as link:
        link.bind((0, 0))
        head = struct.pack("IHHII", 16 + len(body), kind, REQUEST | ACK | flags, 1, 0)
        link.send(head + body)
        error = struct.unpack_from("i", link.recv(65536), 16)[0]
        if error:
            raise OSError(-error, os.strerror(-error))


def add_pair(ours, theirs, peer):
    none = struct.pack("BxHiII", 0, 0, 0, 0, 0)
    far = attribute(1, none + attribute(3, theirs) + attribute(19, struct.pack("I", peer)))
    info = attribute(18, attribute(1, "veth") + attribute(2, far))
    netlink(NEW_LINK, CREATE | EXCLUSIVE, none + attribute(3, ours) + info)


def bring_up(name, *addresses):
    index = socket.if_nametoindex(name)
    netlink(NEW_LINK, 0, struct.pack("BxHiII", 0, 0, index, 1, 1))
    for address, length in addresses:
        family = socket.AF_INET6 if ":" in address else socket.AF_INET
        raw = socket.inet_pton(family, address)
        # Without duplicate address detection, so that an IPv6 address works at once.
        body = struct.pack("BBBBI", family, length, 0x02 if ":" in address else 0, 0, index)
        netlink(NEW_ADDRESS, CREATE | EXCLUSIVE, body + attribute(2, raw) + attribute(1, raw))


def wait_until_running(name):
    """The kernel may take a second to notice both ends are up, and has no IPv6 there before."""
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as any_socket:
        for _ in range(400):
            answer = fcntl.ioctl(any_socket, GET_FLAGS, struct.pack("16sH22x", name.encode(), 0))
            if struct.unpack_from("H", answer, 16)[0] & RUNNING:
                return
            time.sleep(0.01)
    raise OSError(f"{name} never came up")


def default_route(gateway, name):
    family = socket.AF_INET6 if ":" in gateway else socket.AF_INET
    body = struct.pack("BBBBBBBBI", family, 0, 0, 0, 254, 3, 0, 1, 0)
    index = struct.pack("i", socket.if_nametoindex(name))
    way = attribute(5, socket.inet_pton(family, gateway)) + attribute(4, index)
    netlink(NEW_ROUTE, CREATE | EXCLUSIVE, body + way)


def in_thread(work, *arguments):
    threading.Thread(target=work, args=arguments, daemon=True).start()


def watch(name):
    sniffer = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(3))
    sniffer.bind((name, 0))

    def look():
        while True:
            try:
                frame, origin = sniffer.recvfrom(65536)
            except OSError:
                return
            kind = struct.unpack_from("!H", frame, 12)[0]
            if origin[2] == socket.PACKET_OUTGOING:
                continue
            if kind == 0x0806:
                say(f"seen {name} arp")
            elif kind == 0x0800:
                say(f"seen {name} {KINDS.get(frame[23], 'other')}")
            elif kind == 0x86DD and frame[20] in KINDS:
                # The rest is the kernel looking for neighbours, which it does without the guest.
                say(f"seen {name} {KINDS[frame[20]]}6")

    in_thread(look)


def answer_udp(port, change):
    server = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
    server.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
    server.bind(("::", port))
    while True:
        data, sender = server.recvfrom(65536)
        server.sendto(change(data), sender)


def answer_tcp(port):
    server = socket.create_server(("::", port), family=socket.AF_INET6, dualstack_ipv6=True)
    kept = []
    while True:
        client, _ = server.accept()
        client.sendall(b"hello")
        kept.append(client)


def connect_soon(address, port):
    """To a server that is just starting."""
    for _ in range(400):
        try:
            return socket.create_connection((address, port), 5)
        except ConnectionRefusedError:
            time.sleep(0.01)
    raise OSError(f"nothing listens on {address}")


def open_probe(bound):
    """An open IPv6 connection to the peer's address on the VPN, bound as the helper binds or not."""
    probe = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
    if bound:
        probe.setsockopt(socket.SOL_SOCKET, BIND_TO_INDEX, socket.if_nametoindex("vpn0"))
    probe.settimeout(5)
    probe.connect(("fd09::2", 7777))
    assert probe.recv(16) == b"hello"
    probe.setblocking(False)
    return probe


def far_end(orders, done):
    ctypes.CDLL(None, use_errno=True).unshare(CLONE_NEWNET)
    done.sendall(b"!")
    in_thread(answer_udp, 7777, lambda data: b"echo " + data)
    # A name server that gives each question back as its answer.
    in_thread(answer_udp, 53, lambda data: data[:2] + bytes([data[2] | 0x80]) + data[3:])
    in_thread(answer_tcp, 7777)
    while name := orders.recv(16).decode():
        if name == "vpn1":
            bring_up(name, ("10.9.0.2", 24), ("9.9.9.9", 32), ("fd09::2", 64))
        else:
            bring_up(name, ("10.8.0.2", 24), ("fd08::2", 64))
        watch(name)
        done.sendall(b"!")
        # Its other end comes up now.
        wait_until_running(name)
        done.sendall(b"!")
    os._exit(0)


def main():
    orders, orders_there = socket.socketpair()
    done, done_there = socket.socketpair()
    peer = os.fork()
    if peer == 0:
        orders.close()
        far_end(orders_there, done_there)
    orders_there.close()
    done.recv(1)

    def join(ours, theirs, *addresses):
        add_pair(ours, theirs, peer)
        orders.sendall(theirs.encode())
        done.recv(1)
        bring_up(ours, *addresses)
        wait_until_running(ours)
        done.recv(1)

    try:
        bring_up("lo")
        join("vpn0", "vpn1", ("10.9.0.1", 24), ("fd09::1", 64))
        # A packet whose source is the VPN's address needs a link-local one here to find the gateway
        # with, and the kernel's own takes a second to be sure of itself.
        join("wan0", "wan1", ("10.8.0.1", 24), ("fd08::1", 64), ("fe80::8:1", 64))
        default_route("10.8.0.2", "wan0")
        default_route("fd08::2", "wan0")
    except OSError as error:
        say(f"unavailable {error}")
        return
    helper = subprocess.Popen(sys.argv[1:], stdin=subprocess.DEVNULL, stdout=2)
    say("ready")
    probe = None
    for line in sys.stdin:
        command, *more = line.split()
        if command == "cut":
            netlink(DELETE_LINK, 0, struct.pack("BxHiII", 0, 0, socket.if_nametoindex("vpn0"), 0, 0))
            say("did cut")
        elif command == "mend":
            join("vpn0", "vpn1", ("10.9.0.1", 24), ("fd09::1", 64))
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
                probe.settimeout(5)
                probe.sendto(b"mended", ("10.9.0.2", 7777))
                say(f"did mend {probe.recv(64).decode()}")
        elif command == "address":
            # As from a new Wi-Fi or VPN, with a service on every address of this side.
            bring_up("lo", ("10.7.0.7", 32), ("fd07::7", 128))
            in_thread(answer_tcp, 7777)
            for address in ("10.7.0.7", "fd07::7"):
                with connect_soon(address, 7777) as client:
                    assert client.recv(16) == b"hello"
            say("did address")
        elif command == "probe":
            probe = open_probe(bound=more[0] == "bound")
            say("did probe")
        elif command == "send":
            try:
                probe.send(b"still here?")
            except OSError as error:
                say(f"did send {error}")
            else:
                say("did send")
        elif command in ("tcp", "udp"):
            # Through one of the host's forwards into the guest.
            kind = socket.SOCK_STREAM if command == "tcp" else socket.SOCK_DGRAM
            with socket.socket(socket.AF_INET, kind) as client:
                client.settimeout(5)
                client.connect(("127.0.0.1", int(more[0])))
                client.sendall(b"from the host")
                say(f"did {command} {client.recv(64).decode()}")
    helper.terminate()
    helper.wait()


main()
