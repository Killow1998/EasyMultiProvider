import { rmSync } from 'node:fs';

const groups = new Set();
process.on('message', ({ started, exited }) => {
  if (started) groups.add(started);
  else groups.delete(exited);
});

process.once('disconnect', () => {
  for (const pid of groups) {
    try { process.kill(-pid, 'SIGKILL'); }
    catch (error) { if (error.code !== 'ESRCH') throw error; }
  }
  rmSync(process.argv[2], { recursive: true, force: true });
});
