// Shared target selector for the client test suites: the native client of the McpHub binary
// (`McpHub client`), named by `MCPHUB_TEST_BINARY=/path/to/McpHub`.

const binary = process.env.MCPHUB_TEST_BINARY;
if (!binary) {
  throw new Error(
    'MCPHUB_TEST_BINARY is not set: point it at the McpHub binary to test, e.g. MCPHUB_TEST_BINARY=$PWD/../target/debug/McpHub node test-offline.js'
  );
}

export function clientTarget() {
  return {
    command: binary,
    args: ['client'],
    env: {}
  };
}
