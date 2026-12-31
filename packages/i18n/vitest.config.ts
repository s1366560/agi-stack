import { defineConfig } from 'vitest/config';

const nodeMajor = Number.parseInt(process.versions.node.split('.')[0] ?? '0', 10);
const workerExecArgv = nodeMajor >= 25 ? ['--no-experimental-webstorage'] : [];

export default defineConfig({
  test: {
    environment: 'jsdom',
    globals: true,
    poolOptions: {
      forks: { execArgv: workerExecArgv },
      threads: { execArgv: workerExecArgv },
    },
  },
});
