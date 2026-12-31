#!/usr/bin/python3
"""Bridge the hosted ACP requests and replies to the test."""

import os
import select
import socket
import sys
from pathlib import Path

port = int(Path("steering-port").read_text())
with socket.create_connection(("127.0.0.1", port)) as peer:
    while True:
        readable, _, _ = select.select([sys.stdin.fileno(), peer], [], [])
        for source in readable:
            if source is peer:
                data = peer.recv(65536)
                if not data:
                    sys.exit(0)
                sys.stdout.buffer.write(data)
                sys.stdout.buffer.flush()
            else:
                data = os.read(source, 65536)
                if not data:
                    sys.exit(0)
                peer.sendall(data)
