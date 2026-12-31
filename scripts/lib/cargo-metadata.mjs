import { execFileSync } from 'node:child_process';

export function cargoMetadata(root) {
  return JSON.parse(execFileSync('cargo', ['metadata', '--no-deps', '--format-version', '1'], {
    cwd: root, encoding: 'utf8', maxBuffer: 16 * 1024 * 1024,
  }));
}
