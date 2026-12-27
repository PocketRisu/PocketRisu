import { spawnSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'
import { expect, test } from 'vitest'

// Exercise the standalone updater without downloading or touching a package.
const updater = fileURLToPath(new URL('../../scripts/updater.cjs', import.meta.url))
const probe = [
  "const { Readable } = require('node:stream')",
  "Object.defineProperty(process, 'platform', { value: process.argv[1] })",
  "Object.defineProperty(process, 'arch', { value: process.argv[2] })",
  "require('node:https').get = (_url, _opts, done) => {",
  "  console.log('release lookup')",
  "  const res = Readable.from([Buffer.from(JSON.stringify({ tag_name: 'v999.0', assets: [] }))])",
  "  done(Object.assign(res, { statusCode: 200 }))",
  "  return res",
  "}",
  "require(process.argv[3])",
].join('\n')

function run(platform: string, arch: string) {
  return spawnSync(process.execPath, ['-e', probe, platform, arch, updater], { encoding: 'utf8', timeout: 5000 })
}

test.each([['android', 'arm64'], ['android', 'x64'], ['freebsd', 'x64'], ['linux', 'arm']])(
  'never selects another platform or CPU for %s/%s', (os, arch) => {
    const result = run(os, arch)
    expect(result.status).toBe(1)
    expect(result.stdout).not.toContain('release lookup')
    expect(result.stderr).toContain(os + '-' + arch)
    if (os === 'android') expect(result.stderr).toMatch(/Termux.*manual/i)
  },
)

test.each([
  ['linux', 'x64', 'linux-x64'], ['linux', 'arm64', 'linux-arm64'],
  ['darwin', 'arm64', 'macos-arm64'], ['win32', 'x64', 'win-x64'],
])('retains the release target for %s/%s', (os, arch, suffix) => {
  const result = run(os, arch)
  expect(result.stderr).toContain('No portable package found for ' + suffix)
  expect(result.stdout).toContain('release lookup')
})
