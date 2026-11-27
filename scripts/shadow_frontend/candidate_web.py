"""Serve candidate assets against a disposable backend for preview and acceptance."""
import http.client
import mimetypes
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit


BACKEND_ASSETS = {
    '/assets/app-icon.png', '/assets/app-icon-source.png',
}


def forward_stream(handler, response):
    try:
        handler.send_response(response.status)
        handler.send_header('Content-Type', response.getheader('Content-Type'))
        handler.send_header('Cache-Control', 'no-store')
        handler.send_header('X-Content-Type-Options', 'nosniff')
        handler.send_header('Connection', 'close')
        handler.end_headers()
        handler.close_connection = True
        while line := response.readline():
            handler.wfile.write(line)
            handler.wfile.flush()
    except (BrokenPipeError, ConnectionResetError):
        pass


def asset_file(web, name):
    if name == 'legacy-v2/panel.js':
        return web / name
    if '/' in name or '\\' in name or name in {'', '.', '..'}:
        return None
    if name.startswith('tutorial-') and name.endswith('.gif'):
        return web.parents[2] / 'docs/assets/tutorials' / name.removeprefix('tutorial-')
    if name == 'emp-icon.png':
        return web.parents[2] / 'assets/branding/easy-multi-provider-icon-1024.png'
    if name == 'emp-icon-mono.svg':
        return web.parents[2] / 'assets/branding/native/easy-multi-provider-tray.svg'
    return web / name


def candidate_frontend(stack, backend, web, index_extra="", port=0, index_head="", pages=None):
    destination = urlsplit(backend)

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def serve(self):
            path = urlsplit(self.path).path
            backend_asset = path in BACKEND_ASSETS or (path.startswith('/assets/module-') and path.endswith('.js')
                                                       and path not in {'/assets/module-settings.js', '/assets/module-panel.js'})
            if self.command == 'GET' and path in (pages or {}):
                body = pages[path]().encode()
                status, content_type = 200, 'text/html; charset=utf-8'
            elif path.startswith('/api/recovery'):
                # Recovery demos simulate requests in the page; never forward a reset.
                status, content_type, body = 403, 'application/json', b'{"error":"preview_only"}'
            elif self.command == 'GET' and (path == '/' or path.startswith('/assets/')) and not backend_asset:
                name = 'index.html' if path == '/' else path.removeprefix('/assets/')
                asset = asset_file(web, name)
                if asset is None or not asset.is_file():
                    self.send_error(404)
                    return
                body = asset.read_bytes()
                if name == "index.html" and index_extra:
                    extra = index_extra() if callable(index_extra) else index_extra
                    body = body.replace(b"</body>", extra.encode() + b"</body>")
                if name == "index.html" and index_head:
                    body = body.replace(b"<head>", b"<head>"+index_head.encode())
                status, content_type = 200, mimetypes.guess_type(name)[0] or 'application/octet-stream'
            elif path == '/api/accounts/events':
                status, content_type, body = 204, 'text/event-stream', b''
            else:
                body = self.rfile.read(int(self.headers.get('Content-Length', 0)))
                if path == '/api/migration/preview' and self.server.preview_gate:
                    self.server.preview_started.set()
                    self.server.preview_gate.wait(60)
                headers = {key: value for key, value in self.headers.items()
                           if key.lower() not in {'host', 'origin', 'connection'}}
                if 'Origin' in self.headers:
                    headers['Origin'] = backend
                # Unoptimized scrypt is slow; preview generation keeps its normal deadline.
                timeout = 90 if path in {'/api/migration/decode', '/api/migration/export', '/api/migration/lan/start', '/api/migration/lan/receive'} else 15
                connection = http.client.HTTPConnection(destination.hostname, destination.port, timeout=timeout)
                try:
                    connection.request(self.command, self.path, body=body, headers=headers)
                    response = connection.getresponse()
                    if response.getheader('Content-Type', '').startswith('text/event-stream'):
                        return forward_stream(self, response)
                    status, content_type, body = response.status, response.getheader('Content-Type'), response.read()
                finally:
                    connection.close()
            try:
                self.send_response(status)
                self.send_header('Content-Type', content_type or 'application/json')
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError):
                pass  # An intentionally cancelled fixture request.

        do_GET = serve
        do_POST = serve
        do_PUT = serve
        do_DELETE = serve

    server = ThreadingHTTPServer(('127.0.0.1', port), Handler)
    server.preview_gate = None
    server.preview_started = threading.Event()
    stack.callback(server.server_close)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    stack.callback(server.shutdown)
    return f'http://127.0.0.1:{server.server_port}', server
