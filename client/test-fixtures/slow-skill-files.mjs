// Test only, loaded with `node --import`: reading a file whose path contains
// MCPHUB_TEST_SLOW_PATH takes MCPHUB_TEST_SLOW_MS longer, as on a slow disk. The client knows
// nothing about it.
import fs from 'node:fs';
import { syncBuiltinESMExports } from 'node:module';

const slowPath = process.env.MCPHUB_TEST_SLOW_PATH;
const slowMs = Number(process.env.MCPHUB_TEST_SLOW_MS);
const readFile = fs.promises.readFile;
fs.promises.readFile = async (path, ...options) => {
  if (typeof path === 'string' && path.includes(slowPath)) {
    await new Promise((resolve) => setTimeout(resolve, slowMs));
  }
  return readFile(path, ...options);
};
syncBuiltinESMExports();
