// DIAGNOSTIC TEMPORAIRE (wip/ci-client) : à retirer avant le commit final.
import { watch, readdirSync } from 'node:fs';
import { chmod, mkdir, mkdtemp, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const say = (line) => console.error(`[diag] ${line}`);
async function scenario(label, withLockedFile) {
  const root = await mkdtemp(join(tmpdir(), 'diag-watch-'));
  await mkdir(join(root, 'skills', 'locked'), { recursive: true });
  await mkdir(join(root, 'vendor', 'pdf-tools'), { recursive: true });
  await writeFile(join(root, 'skills', 'locked', 'private.md'), 'x');
  await writeFile(join(root, 'vendor', 'pdf-tools', 'SKILL.md'), 'x');
  if (withLockedFile) await chmod(join(root, 'skills', 'locked', 'private.md'), 0o000);
  say(`${label}: uid=${process.getuid()} node=${process.version} readdir(root)=${readdirSync(root)}`);
  if (withLockedFile) {
    try {
      watch(join(root, 'skills', 'locked', 'private.md'), { persistent: false }).close();
      say(`${label}: watch(private.md) ok`);
    } catch (error) {
      say(`${label}: watch(private.md) throws ${error.code}`);
    }
  }
  const events = [];
  let threw = 'no';
  let errorEvent = 'none';
  try {
    const watcher = watch(root, { recursive: true, persistent: false }, (event, file) => {
      events.push(`${event}:${file}`);
    });
    watcher.on('error', (error) => {
      errorEvent = error.code;
    });
  } catch (error) {
    threw = error.code;
  }
  events.length = 0;
  await mkdir(join(root, 'vendor', 'changelog'));
  await writeFile(join(root, 'vendor', 'changelog', 'SKILL.md'), 'x');
  await new Promise((resolve) => setTimeout(resolve, 2_000));
  say(`${label}: watch threw=${threw} error event=${errorEvent} events after adding vendor/changelog=[${events}]`);
}
await scenario('all readable', false);
await scenario('one unreadable file', true);
