"""The target pod's servers: a TCP echo, a UDP echo and a tiny HTTP server.

Synthetic, standard library only. The HTTP answer names the pod's run id, so a probe can tell the
pod's answer from its own (stolen) answer.
"""

import asyncio
import os

RUN = os.environ.get("MWST_RUN", "unknown")
TCP_ECHO_PORT = 7001
UDP_ECHO_PORT = 7002
HTTP_PORT = 18080


async def tcp_echo(reader, writer):
    try:
        while data := await reader.read(65536):
            writer.write(data)
            await writer.drain()
    except ConnectionError:
        pass
    finally:
        writer.close()


class UdpEcho(asyncio.DatagramProtocol):
    def connection_made(self, transport):
        self.transport = transport

    def datagram_received(self, data, addr):
        self.transport.sendto(data, addr)


async def http(reader, writer):
    try:
        request = await reader.readuntil(b"\r\n\r\n")
        path = request.split(b" ", 2)[1].decode("ascii", "replace") if b" " in request else "/"
        body = f"pod:{RUN} path={path}\n".encode()
        writer.write(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n"
            + f"Content-Length: {len(body)}\r\n\r\n".encode()
            + body
        )
        await writer.drain()
    except (asyncio.IncompleteReadError, asyncio.LimitOverrunError, ConnectionError):
        pass
    finally:
        writer.close()


async def main():
    loop = asyncio.get_running_loop()
    await loop.create_datagram_endpoint(UdpEcho, local_addr=("0.0.0.0", UDP_ECHO_PORT))
    echo = await asyncio.start_server(tcp_echo, "0.0.0.0", TCP_ECHO_PORT)
    web = await asyncio.start_server(http, "0.0.0.0", HTTP_PORT)
    print(f"mwst target {RUN}: tcp {TCP_ECHO_PORT}, udp {UDP_ECHO_PORT}, http {HTTP_PORT}", flush=True)
    async with echo, web:
        await asyncio.gather(echo.serve_forever(), web.serve_forever())


asyncio.run(main())
