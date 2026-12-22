/**
 * Spawn a RisuAI-NodeOnly server in isolation using a temporary save directory.
 *
 * Strategy: run `node <project>/server/node/server.cjs` with cwd set to a temp
 * directory.  The server resolves `save/` relative to cwd, but loads code via
 * __dirname, so no symlinks or copies are needed.
 */
import { spawn, type ChildProcess } from 'node:child_process'
import { mkdtemp, mkdir, writeFile, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import path from 'node:path'

const PROJECT_ROOT = path.resolve(import.meta.dirname, '..', '..', '..')
const SERVER_SCRIPT = path.join(PROJECT_ROOT, 'server', 'node', 'server.cjs')
const RUST_SERVER_BIN = process.env.POCKETRISU_RUST_BIN
  || path.join(
    PROJECT_ROOT,
    'server',
    'rust',
    'target',
    'debug',
    process.platform === 'win32' ? 'pocketrisu-server.exe' : 'pocketrisu-server',
  )

const TEST_PASSWORD = 'compat-test-pass'

export interface ServerHandle {
  port: number
  password: string
  cwd: string
  /** The server process, for tests that signal it directly. */
  child: ChildProcess
  /** Kill the server and clean up the temp directory. */
  cleanup: () => Promise<void>
}

export interface SpawnServerOptions {
  /** Extra env vars to pass to the spawned server process. */
  env?: Record<string, string>
  /** Spawn the Rust port instead of server/node/server.cjs. */
  rust?: boolean
  /**
   * Seed files into the temp `save/` directory BEFORE the server boots — e.g.
   * to plant an old hex-named save folder and exercise migrateFromSaveDir.
   * Receives the absolute path to the `save/` dir.
   */
  seedSave?: (saveDir: string) => Promise<void>
}

export async function spawnServer(opts: SpawnServerOptions = {}): Promise<ServerHandle> {
  const tempDir = await mkdtemp(path.join(tmpdir(), 'risu-compat-'))
  await mkdir(path.join(tempDir, 'save'), { recursive: true })
  await mkdir(path.join(tempDir, 'backups'), { recursive: true })
  await writeFile(path.join(tempDir, 'save', '__password'), TEST_PASSWORD, 'utf-8')
  if (opts.seedSave) await opts.seedSave(path.join(tempDir, 'save'))

  const requestedPort = opts.env?.PORT ?? '0'
  const useRust = opts.rust ?? process.env.POCKETRISU_RUST_SERVER === '1'
  const child: ChildProcess = spawn(
    useRust ? RUST_SERVER_BIN : process.execPath,
    useRust
      ? ['--port', requestedPort, '--save', path.join(tempDir, 'save')]
      : [SERVER_SCRIPT],
    {
      cwd: tempDir,
      env: { ...process.env, NODE_ENV: 'test', ...opts.env, PORT: requestedPort },
      stdio: ['ignore', 'pipe', 'pipe'],
    },
  )

  // Track exit state early so startup failures and cleanup never hang
  let exited = child.exitCode !== null
  child.on('exit', () => { exited = true })

  const waitForExit = (ms: number) =>
    exited
      ? Promise.resolve()
      : new Promise<void>((resolve) => {
          const onExit = () => {
            clearTimeout(timer)
            resolve()
          }
          const timer = setTimeout(() => {
            child.off('exit', onExit)
            resolve()
          }, ms)
          timer.unref?.()
          child.once('exit', onExit)
        })

  let stdoutBuf = ''
  let stderrBuf = ''
  child.stderr?.on('data', (chunk: Buffer) => { stderrBuf += chunk.toString() })

  const port = await new Promise<number>((resolve, reject) => {
    let settled = false
    let spawnFailed = false
    const finishErr = async (err: Error) => {
      if (settled) return
      settled = true
      clearTimeout(timeout)
      child.stdout?.off('data', onStdout)
      child.off('error', onError)
      child.off('exit', onEarlyExit)
      if (!exited && !spawnFailed && child.pid !== undefined) {
        try { child.kill('SIGKILL') } catch {}
        await waitForExit(1000)
      }
      await rm(tempDir, { recursive: true, force: true }).catch(() => {})
      reject(err)
    }

    const timeout = setTimeout(() => {
      void finishErr(new Error(`Server did not start within 30 s.\nstdout: ${stdoutBuf}\nstderr: ${stderrBuf}`))
    }, 30_000)

    const onStdout = (chunk: Buffer) => {
      stdoutBuf += chunk.toString()
      let detectedPort: number | null = null
      if (useRust) {
        const m = stdoutBuf.match(/listening on https?:\/\/.+:(\d+)/)
        if (m) detectedPort = Number(m[1])
      } else if (stdoutBuf.includes('[Server]') && stdoutBuf.includes('server is running')) {
        const m = stdoutBuf.match(/\[Server\] https?:\/\/localhost:(\d+)\//)
        if (m) detectedPort = Number(m[1])
      }
      if (detectedPort && Number.isFinite(detectedPort) && detectedPort > 0) {
        if (settled) return
        settled = true
        clearTimeout(timeout)
        child.stdout?.off('data', onStdout)
        child.off('error', onError)
        child.off('exit', onEarlyExit)
        resolve(detectedPort)
      }
    }

    const onError = (err: Error) => {
      spawnFailed = true
      void finishErr(err)
    }

    const onEarlyExit = (code: number | null) => {
      void finishErr(new Error(`Server exited early with code ${code}.\nstdout: ${stdoutBuf}\nstderr: ${stderrBuf}`))
    }

    child.stdout?.on('data', onStdout)
    child.on('error', onError)
    child.on('exit', onEarlyExit)
  })

  const cleanup = async () => {
    if (!exited) {
      child.kill('SIGTERM')
      await waitForExit(3000)
      if (!exited) {
        try { child.kill('SIGKILL') } catch {}
        await waitForExit(1000)
      }
    }
    await rm(tempDir, { recursive: true, force: true })
  }

  return { port, password: TEST_PASSWORD, cwd: tempDir, child, cleanup }
}
