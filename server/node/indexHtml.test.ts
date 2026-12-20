import { describe, it, expect, afterEach } from 'vitest'
import { spawn, type ChildProcess } from 'node:child_process'
import fs from 'node:fs/promises'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'

const htmlparser = require('node-html-parser') as typeof import('node-html-parser')

const REPO_ROOT = path.resolve(__dirname, '..', '..')
const SERVER_PATH = path.resolve(__dirname, 'server.cjs')
const TEST_PASSWORD = 'index-html-test-pass'

const cleanups: Array<() => Promise<void>> = []

afterEach(async () => {
  while (cleanups.length > 0) {
    const fn = cleanups.pop()!
    await fn().catch(() => {})
  }
})

async function reservePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const srv = net.createServer()
    srv.listen(0, '127.0.0.1', () => {
      const addr = srv.address()
      if (addr && typeof addr === 'object') {
        const port = addr.port
        srv.close(() => resolve(port))
      } else {
        srv.close(() => reject(new Error('Failed to reserve port')))
      }
    })
    srv.on('error', reject)
  })
}

async function startServerWithDist(indexHtml: string): Promise<{ baseUrl: string }> {
  const tempDir = await fs.mkdtemp(path.join(os.tmpdir(), 'risu-index-'))
  await fs.mkdir(path.join(tempDir, 'save'), { recursive: true })
  await fs.mkdir(path.join(tempDir, 'backups'), { recursive: true })
  await fs.mkdir(path.join(tempDir, 'dist'), { recursive: true })
  await fs.writeFile(path.join(tempDir, 'save', '__password'), TEST_PASSWORD, 'utf8')
  await fs.writeFile(path.join(tempDir, 'dist', 'index.html'), indexHtml, 'utf8')

  const port = await reservePort()
  const child: ChildProcess = spawn(process.execPath, [SERVER_PATH], {
    cwd: tempDir,
    env: {
      ...process.env,
      PORT: String(port),
      NODE_ENV: 'test',
      RISU_TUNNEL_DISABLED: 'true',
      RISU_UPDATE_CHECK: 'false',
    },
    stdio: ['ignore', 'pipe', 'pipe'],
  })

  let exited = false
  let stderrBuf = ''
  child.stderr?.on('data', (chunk: Buffer) => { stderrBuf += chunk.toString() })
  child.once('exit', () => { exited = true })

  const stop = async () => {
    if (!exited) {
      child.kill('SIGTERM')
      await new Promise<void>((resolve) => {
        const t = setTimeout(() => {
          try { child.kill('SIGKILL') } catch {}
          resolve()
        }, 3000)
        child.once('exit', () => { clearTimeout(t); resolve() })
      })
    }
    await fs.rm(tempDir, { recursive: true, force: true })
  }
  cleanups.push(stop)

  await new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`Server boot timed out: ${stderrBuf}`)), 10_000)
    child.stdout?.on('data', (chunk: Buffer) => {
      if (chunk.toString().includes('server is running')) {
        clearTimeout(timer)
        resolve()
      }
    })
    child.once('error', (err) => { clearTimeout(timer); reject(err) })
    child.once('exit', (code) => {
      clearTimeout(timer)
      reject(new Error(`Server exited early with ${code}: ${stderrBuf}`))
    })
  })

  return { baseUrl: `http://127.0.0.1:${port}` }
}

describe('node-html-parser index.html injection', () => {
  it('parses the repository index.html Buffer and prepends the runtime script inside head', async () => {
    const mainIndex = await fs.readFile(path.join(REPO_ROOT, 'index.html'))
    const root = htmlparser.parse(mainIndex as unknown as string)
    const head = root.querySelector('head')
    expect(head).not.toBeNull()

    const injected = '<script>globalThis.__NODE__ = true; globalThis.__PATCH_SYNC__ = true</script>'
    head!.innerHTML = injected + head!.innerHTML
    const output = root.toString()

    expect(output).toContain(`<head>${injected}`)
    expect(output).toContain('<!DOCTYPE html>')
    expect(output).toContain('<meta charset="UTF-8"')
    expect(output).toContain('<title>PocketRisu</title>')
    expect(output).toContain('<script type="module" src="/src/main.ts"></script>')
  })

  it('serves GET / with __NODE__ and __PATCH_SYNC__ injected into dist/index.html', async () => {
    const fixtureHtml = [
      '<!DOCTYPE html>',
      '<html lang="ko">',
      '  <head>',
      '    <meta charset="UTF-8" />',
      '    <link rel="stylesheet" crossorigin href="/assets/app.css">',
      '    <!-- pre-existing comment -->',
      '    <title>PocketRisu — 테스트</title>',
      '    <script type="module" crossorigin src="/assets/index.js"></script>',
      '  </head>',
      '  <body>',
      '    <div id="app"></div>',
      '  </body>',
      '</html>',
    ].join('\n')

    const { baseUrl } = await startServerWithDist(fixtureHtml)
    const res = await fetch(`${baseUrl}/`)
    expect(res.status).toBe(200)

    const body = await res.text()
    expect(body).toContain('<head><script>globalThis.__NODE__ = true; globalThis.__PATCH_SYNC__ = true</script>')
    expect(body).toContain('<!DOCTYPE html>')
    expect(body).toContain('<meta charset="UTF-8"')
    expect(body).toContain('<link rel="stylesheet" crossorigin href="/assets/app.css">')
    expect(body).toContain('<title>PocketRisu — 테스트</title>')
    expect(body).toContain('<script type="module" crossorigin src="/assets/index.js"></script>')
    expect(body).toContain('<div id="app"></div>')
  })
})
