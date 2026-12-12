"""Send identical SDK timestamps and random trace IDs to both real receivers."""

import http.client
import http.server
import os
from pathlib import Path
import subprocess
import sys
import threading
from urllib.parse import urlsplit


class Mirror(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        if self.headers.get('Transfer-Encoding') == 'chunked':
            data = bytearray()
            while size := int(self.rfile.readline(), 16):
                data.extend(self.rfile.read(size))
                self.rfile.readline()
            self.rfile.readline()
        else:
            data = self.rfile.read(int(self.headers['Content-Length']))
        headers = {'Content-Type': self.headers['Content-Type']}
        if encoding := self.headers.get('Content-Encoding'):
            headers['Content-Encoding'] = encoding
        for address in (urlsplit(os.environ['OTEL_EXPORTER_OTLP_ENDPOINT']).netloc, sys.argv[1]):
            conn = http.client.HTTPConnection(address, timeout=10)
            conn.request('POST', self.path, data, headers)
            response = conn.getresponse()
            body = response.read()
            conn.close()
            if response.status != 200:
                self.send_error(response.status, repr(body))
                return
        self.send_response(200)
        self.send_header('Content-Type', 'application/x-protobuf')
        self.end_headers()
        self.wfile.write(body)


with http.server.HTTPServer(('127.0.0.1', 0), Mirror) as server:
    threading.Thread(target=server.serve_forever, daemon=True).start()
    env = dict(os.environ, OTEL_EXPORTER_OTLP_ENDPOINT=f'http://127.0.0.1:{server.server_port}')
    for lang in ('python', 'node', 'go', 'java', 'rust'):
        for count in ('10', '25', '7'):
            subprocess.run(['bash', Path(__file__).parent / lang / 'run.sh'], check=True,
                           env=dict(env, SDK_COUNT=count, OTEL_SERVICE_NAME=f'sdk-{lang}'))
    server.shutdown()
