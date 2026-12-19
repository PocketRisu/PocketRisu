package com.pocketrisu.app

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.net.InetAddress
import java.net.ServerSocket
import java.net.SocketTimeoutException
import java.net.URL
import java.util.Collections
import java.util.concurrent.atomic.AtomicInteger
import kotlin.concurrent.thread
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class DownloadFileTest {
  @get:Rule val folder = TemporaryFolder()

  private fun expectIllegalState(block: () -> Unit): IllegalStateException {
    try {
      block()
    } catch (err: IllegalStateException) {
      return err
    }
    fail("Expected IllegalStateException")
    throw AssertionError("unreachable")
  }

  @Test fun reservesUniqueNamesWithoutOverwritingExistingFiles() {
    val original = folder.newFile("export.risup")
    original.writeText("existing")
    val first = uniqueDownloadFile(folder.root, original.name)
    val second = uniqueDownloadFile(folder.root, original.name)
    assertEquals("export (1).risup", first.name)
    assertEquals("export (2).risup", second.name)
    assertTrue(first.exists() && second.exists())
    assertEquals("existing", original.readText())
  }

  @Test fun validatesDownloadUrlOriginAgainstActivePage() {
    assertTrue(
      isAllowedDownloadUrl(
        "http://127.0.0.1:31000/__client/download/abc",
        "http://127.0.0.1:31000/",
      )
    )
    assertTrue(
      isAllowedDownloadUrl(
        "http://localhost:31000/api/backup/export",
        "http://127.0.0.1:31000/?force_app=1",
      )
    )
    assertTrue(
      isAllowedDownloadUrl(
        "https://risu.example.com/api/backup/export",
        "https://risu.example.com:443/app",
      )
    )
    assertTrue(
      isBridgeOrigin(
        "http://127.0.0.1:31000/__client/download/abc",
        "http://127.0.0.1:31000/",
      )
    )
    assertTrue(
      isBridgeOrigin(
        "http://localhost:31000/api/backup/export",
        "http://127.0.0.1:31000/?force_app=1",
      )
    )
    assertFalse(
      isBridgeOrigin(
        "https://risu.example.com/api/backup/export",
        "https://risu.example.com:443/app",
      )
    )

    // Cross-port loopback, external third-party, and protocol mismatches are rejected.
    assertFalse(
      isAllowedDownloadUrl(
        "http://127.0.0.1:31001/__client/download/abc",
        "http://127.0.0.1:31000/",
      )
    )
    assertFalse(
      isAllowedDownloadUrl(
        "https://evil.example/payload.apk",
        "http://127.0.0.1:31000/",
      )
    )
    assertFalse(
      isAllowedDownloadUrl(
        "http://risu.example.com/api/backup/export",
        "https://risu.example.com/app",
      )
    )

    // Non-HTTP schemes, null/blank pages, embedded credentials, and control chars are rejected.
    assertFalse(isAllowedDownloadUrl("file:///etc/passwd", "http://127.0.0.1:31000/"))
    assertFalse(isAllowedDownloadUrl("javascript:alert(1)", "http://127.0.0.1:31000/"))
    assertFalse(isAllowedDownloadUrl("data:text/plain,hi", "http://127.0.0.1:31000/"))
    assertFalse(isAllowedDownloadUrl("content://media/external/downloads/1", "http://127.0.0.1:31000/"))
    assertFalse(isAllowedDownloadUrl("http://127.0.0.1:31000/a", null))
    assertFalse(isAllowedDownloadUrl("http://127.0.0.1:31000/a", "   "))
    assertFalse(
      isAllowedDownloadUrl(
        "http://user:pass@127.0.0.1:31000/a",
        "http://127.0.0.1:31000/",
      )
    )
    assertFalse(
      isAllowedDownloadUrl(
        "http://127.0.0.1:31000/\r\nbad",
        "http://127.0.0.1:31000/",
      )
    )
  }

  @Test fun enforcesSameOriginRedirectsAndRejectsDowngradesOrExternalHosts() {
    val httpOrigin = URL("http://127.0.0.1:31000/start")
    assertEquals(
      "http://127.0.0.1:31000/next/file.bin?ok=1",
      resolveSafeRedirectUrl(httpOrigin, httpOrigin, "/next/file.bin?ok=1").toString(),
    )

    val httpsOrigin = URL("https://risu.example.com/api/export")
    assertEquals(
      "https://risu.example.com:443/api/export2",
      resolveSafeRedirectUrl(httpsOrigin, httpsOrigin, "https://risu.example.com:443/api/export2").toString(),
    )

    expectIllegalState { resolveSafeRedirectUrl(httpsOrigin, httpsOrigin, "http://risu.example.com/api/export") }
    expectIllegalState { resolveSafeRedirectUrl(httpOrigin, httpOrigin, "http://127.0.0.1:31001/other") }
    expectIllegalState { resolveSafeRedirectUrl(httpOrigin, httpOrigin, "https://evil.example/evil") }
    expectIllegalState { resolveSafeRedirectUrl(httpOrigin, httpOrigin, "//evil.example/evil") }
    expectIllegalState { resolveSafeRedirectUrl(httpOrigin, httpOrigin, "file:///etc/passwd") }
    expectIllegalState { resolveSafeRedirectUrl(httpOrigin, httpOrigin, "http://user:pass@127.0.0.1:31000/x") }
    expectIllegalState { resolveSafeRedirectUrl(httpOrigin, httpOrigin, "   ") }
    expectIllegalState { resolveSafeRedirectUrl(httpOrigin, httpOrigin, "/bad\r\nheader") }
  }

  @Test fun openFollowingSafeRedirectsFollowsSameOriginAndRejectsCrossOriginAndNon2xx() {
    val capturedHeaders = Collections.synchronizedList(mutableListOf<List<String>>())
    val server1 = ServerSocket(0, 50, InetAddress.getByName("127.0.0.1"))
    val server2 = ServerSocket(0, 50, InetAddress.getByName("127.0.0.1"))
    val port1 = server1.localPort
    val port2 = server2.localPort
    val server2Hits = AtomicInteger(0)

    val t2 = thread(isDaemon = true) {
      try {
        server2.soTimeout = 3000
        while (!server2.isClosed) {
          try {
            server2.accept().use { sock ->
              server2Hits.incrementAndGet()
              sock.getOutputStream().write(
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nevil"
                  .toByteArray(Charsets.UTF_8)
              )
            }
          } catch (_: SocketTimeoutException) {
            break
          }
        }
      } catch (_: Exception) {
      }
    }

    val t1 = thread(isDaemon = true) {
      try {
        for (reqIdx in 0 until 7) {
          server1.accept().use { sock ->
            val reader = sock.getInputStream().bufferedReader(Charsets.UTF_8)
            val lines = mutableListOf<String>()
            while (true) {
              val line = reader.readLine() ?: break
              if (line.isEmpty()) break
              lines.add(line)
            }
            capturedHeaders.add(lines)
            val requestLine = lines.firstOrNull().orEmpty()
            val response = when {
              requestLine.startsWith("GET /start ") ->
                "HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
              requestLine.startsWith("GET /final ") ->
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
              requestLine.startsWith("GET /__client/download/tok1 ") ->
                "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nstaged"
              requestLine.startsWith("GET /cross ") ->
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:$port2/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
              requestLine.startsWith("GET /not-found ") ->
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
              requestLine.startsWith("GET /server-error ") ->
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
              else ->
                "HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            }
            sock.getOutputStream().write(response.toByteArray(Charsets.UTF_8))
            sock.getOutputStream().flush()
          }
        }
      } catch (_: Exception) {
      }
    }

    try {
      val (conn, finalUrl) = openFollowingSafeRedirects(
        "http://127.0.0.1:$port1/start",
        "PocketRisuTest/1.0",
        "sid=secret",
      )
      try {
        assertEquals("http://127.0.0.1:$port1/final", finalUrl)
        assertEquals("ok", conn.inputStream.readBytes().toString(Charsets.UTF_8))
      } finally {
        conn.disconnect()
      }
      assertEquals(2, capturedHeaders.size)
      assertFalse(capturedHeaders[1].any { it.startsWith("X-PocketRisu-Consume:", ignoreCase = true) })
      assertTrue(capturedHeaders[1].any { it.equals("Cookie: sid=secret", ignoreCase = true) })

      val (stagedConn, stagedUrl) = openFollowingSafeRedirects(
        "http://127.0.0.1:$port1/__client/download/tok1",
        "PocketRisuTest/1.0",
        "sid=secret",
      )
      try {
        assertEquals("http://127.0.0.1:$port1/__client/download/tok1", stagedUrl)
        assertEquals("staged", stagedConn.inputStream.readBytes().toString(Charsets.UTF_8))
      } finally {
        stagedConn.disconnect()
      }
      assertEquals(3, capturedHeaders.size)
      assertTrue(capturedHeaders[2].any { it.equals("X-PocketRisu-Consume: 1", ignoreCase = true) })
      assertTrue(capturedHeaders[2].any { it.equals("Cookie: sid=secret", ignoreCase = true) })

      val crossErr = expectIllegalState {
        openFollowingSafeRedirects("http://127.0.0.1:$port1/cross", null, "sid=secret")
      }
      assertTrue(crossErr.message.orEmpty().contains("Cross-origin redirect blocked"))
      assertEquals(0, server2Hits.get())

      val err404 = expectIllegalState {
        openFollowingSafeRedirects("http://127.0.0.1:$port1/not-found", null, null)
      }
      assertTrue(err404.message.orEmpty().contains("HTTP 404"))

      val err500 = expectIllegalState {
        openFollowingSafeRedirects("http://127.0.0.1:$port1/server-error", null, null)
      }
      assertTrue(err500.message.orEmpty().contains("HTTP 500"))

      val err304 = expectIllegalState {
        openFollowingSafeRedirects("http://127.0.0.1:$port1/not-modified", null, null)
      }
      assertTrue(err304.message.orEmpty().contains("HTTP 304"))
    } finally {
      server1.close()
      server2.close()
      t1.join(1000)
      t2.join(1000)
    }
  }

  @Test fun enforcesBoundedDownloadCopyLimit() {
    assertEquals(
      MAX_STAGED_DOWNLOAD_BYTES,
      maxDownloadBytesForUrl("http://127.0.0.1:31000/__client/download/abc123"),
    )
    assertEquals(
      MAX_BACKEND_DOWNLOAD_BYTES,
      maxDownloadBytesForUrl("http://127.0.0.1:31000/api/backup/export"),
    )

    val exactOut = ByteArrayOutputStream()
    val copied = copyWithLimit(ByteArrayInputStream(ByteArray(16) { 0x41 }), exactOut, 16)
    assertEquals(16L, copied)
    assertEquals(16, exactOut.size())

    val overflowOut = ByteArrayOutputStream()
    val err = expectIllegalState {
      copyWithLimit(ByteArrayInputStream(ByteArray(17) { 0x42 }), overflowOut, 16)
    }
    assertTrue(err.message.orEmpty().contains("exceeds maximum allowed size"))
  }

  @Test fun sanitizesControlCharactersAndTrailingDotsSpaces() {
    assertEquals("evil_name_.bin", sanitizeDownloadName("../../evil:name?.bin"))
    assertEquals("a_b.bin", sanitizeDownloadName("a\u007Fb.bin"))
    assertEquals("bad_name", sanitizeDownloadName("bad\u0000\u007fname"))
    assertEquals("export.risup", sanitizeDownloadName("  export.risup. .  "))
    assertEquals("foo", sanitizeDownloadName("foo. . "))
    assertEquals("download.bin", sanitizeDownloadName(" . . "))
    assertEquals("download.bin", sanitizeDownloadName(".."))
    assertEquals("download.bin", sanitizeDownloadName("..."))
  }

  @Test fun sanitizesAndBoundsDownloadFilenamesWithoutSplittingCodepointsOrExtension() {
    val longAscii = "${"a".repeat(300)}.risubackup"
    val sanitizedAscii = sanitizeDownloadName(longAscii)
    assertTrue(sanitizedAscii.endsWith(".risubackup"))
    assertTrue(sanitizedAscii.toByteArray(Charsets.UTF_8).size <= MAX_DOWNLOAD_FILENAME_BYTES)

    val longKorean = "${"가".repeat(90)}.charx"
    val sanitizedKorean = sanitizeDownloadName(longKorean)
    assertTrue(sanitizedKorean.endsWith(".charx"))
    assertTrue(sanitizedKorean.toByteArray(Charsets.UTF_8).size <= MAX_DOWNLOAD_FILENAME_BYTES)

    val longEmoji = "${"😀".repeat(60)}.bin"
    val sanitizedEmoji = sanitizeDownloadName(longEmoji)
    assertTrue(sanitizedEmoji.endsWith(".bin"))
    assertTrue(sanitizedEmoji.toByteArray(Charsets.UTF_8).size <= MAX_DOWNLOAD_FILENAME_BYTES)
    // Ensure valid UTF-16 surrogates (no unpaired high/low surrogates)
    assertEquals(sanitizedEmoji, String(sanitizedEmoji.toByteArray(Charsets.UTF_8), Charsets.UTF_8))
  }
}
