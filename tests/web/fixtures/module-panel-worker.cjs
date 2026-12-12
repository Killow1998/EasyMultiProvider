let buffer = Buffer.alloc(0);
process.stdin.on('data', data => {
  buffer = Buffer.concat([buffer, data]);
  for (;;) {
    const boundary = buffer.indexOf('\r\n\r\n');
    if (boundary === -1) return;
    const length = Number(buffer.subarray(0, boundary).toString().split(':')[1]);
    const end = boundary + 4 + length;
    if (buffer.length < end) return;
    const {id, method, params} = JSON.parse(buffer.subarray(boundary + 4, end));
    buffer = buffer.subarray(end);
    if (id == null) continue;
    const result = method === 'module.initialize' ? {manifest}
      : method === 'module.panel.read' && params.entry === 'panel.js' ? panelSource : null;
    const reply = JSON.stringify({jsonrpc:'2.0', id, result});
    process.stdout.write(`Content-Length: ${Buffer.byteLength(reply)}\r\n\r\n${reply}`);
  }
});
