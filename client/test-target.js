// Shared target selector for the client test suites.
// By default every suite runs the Node client (`index.js` or `MCPHUB_CLIENT_ENTRY`).
// Setting `MCPHUB_TEST_BINARY=/path/to/McpHub` runs the same suite against the native Rust client
// (`McpHub client` with `MCPHUB_CLIENT=native`).

export const nativeBinary = process.env.MCPHUB_TEST_BINARY || '';

export function clientTarget(defaultEntry = process.env.MCPHUB_CLIENT_ENTRY ?? 'index.js') {
  if (nativeBinary) {
    return {
      command: nativeBinary,
      args: ['client'],
      env: { MCPHUB_CLIENT: 'native' }
    };
  }
  return {
    command: process.execPath,
    args: [defaultEntry],
    env: {}
  };
}
