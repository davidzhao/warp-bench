#!/usr/bin/env python3
"""Tiny UDP impairment proxy for local testing (no root/tc needed).

  udp-impair.py LISTEN_PORT TARGET_HOST:PORT --delay-ms 50 --loss 0.03

Applies one-way delay and random loss in both directions. Only meant for
testing the harness against a local relay; real runs use your network
simulator so both stacks are shaped identically.
"""
import argparse, asyncio, random

class Upstream(asyncio.DatagramProtocol):
    def __init__(self, proxy, client):
        self.proxy, self.client = proxy, client
    def connection_made(self, t):
        self.t = t
    def datagram_received(self, data, _):
        self.proxy.impair(lambda: self.proxy.down.sendto(data, self.client))

class Proxy(asyncio.DatagramProtocol):
    def __init__(self, target, delay, loss):
        self.target, self.delay, self.loss, self.ups = target, delay, loss, {}
    def connection_made(self, t):
        self.down = t
    def impair(self, fn):
        if random.random() < self.loss:
            return
        asyncio.get_running_loop().call_later(self.delay, fn)
    def datagram_received(self, data, client):
        up = self.ups.get(client)
        if up is None:
            loop = asyncio.get_running_loop()
            fut = loop.create_datagram_endpoint(lambda: Upstream(self, client), remote_addr=self.target)
            task = asyncio.ensure_future(fut)
            self.ups[client] = task
            up = task
        async def send():
            t, _ = await up
            t.sendto(data)
        self.impair(lambda: asyncio.ensure_future(send()))

async def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("listen", type=int)
    ap.add_argument("target")
    ap.add_argument("--delay-ms", type=float, default=50)
    ap.add_argument("--loss", type=float, default=0.0)
    a = ap.parse_args()
    host, port = a.target.rsplit(":", 1)
    loop = asyncio.get_running_loop()
    await loop.create_datagram_endpoint(
        lambda: Proxy((host, int(port)), a.delay_ms / 1000, a.loss), local_addr=("127.0.0.1", a.listen))
    await asyncio.Event().wait()

asyncio.run(main())
