export default {
  test: {
    globals: true,
    environment: 'jsdom',
    // Use jsdom's per-test storage even when Node exposes its own globals.
    poolOptions: {
      forks: { execArgv: ['--no-experimental-webstorage'] },
      threads: { execArgv: ['--no-experimental-webstorage'] },
    },
  },
};
