package com.pocketrisu.app

import android.Manifest
import android.content.ContentValues
import android.content.pm.PackageManager
import android.graphics.Color
import android.media.MediaScannerConnection
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Environment
import android.provider.MediaStore
import android.view.View
import android.webkit.CookieManager
import android.webkit.URLUtil
import android.webkit.WebSettings
import android.webkit.WebView
import android.widget.Toast
import androidx.activity.OnBackPressedCallback
import androidx.activity.SystemBarStyle
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import java.io.File
import java.io.FileOutputStream
import java.io.InputStream
import java.io.OutputStream
import java.net.HttpURLConnection
import java.net.URL
import java.util.UUID
import java.util.concurrent.Executors

class MainActivity : TauriActivity() {
  private val downloadExecutor = Executors.newFixedThreadPool(2)
  private val pendingDownloads = mutableListOf<() -> Unit>()
  private val localNetworkPermission = registerForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
    if (!granted) {
      Toast.makeText(applicationContext, "Local network permission is required to connect to LAN servers", Toast.LENGTH_LONG).show()
    }
  }
  private val storagePermission = registerForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
    if (granted) {
      pendingDownloads.forEach { it() }
    } else {
      Toast.makeText(applicationContext, "Storage permission is required to save downloads", Toast.LENGTH_LONG).show()
    }
    pendingDownloads.clear()
  }
  @Volatile private var activeWebView: WebView? = null

  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge(
      statusBarStyle = SystemBarStyle.dark(Color.TRANSPARENT),
      navigationBarStyle = SystemBarStyle.dark(Color.TRANSPARENT),
    )
    super.onCreate(savedInstanceState)

    if (Build.VERSION.SDK_INT >= 37 &&
      ContextCompat.checkSelfPermission(this, Manifest.permission.ACCESS_LOCAL_NETWORK) != PackageManager.PERMISSION_GRANTED
    ) {
      localNetworkPermission.launch(Manifest.permission.ACCESS_LOCAL_NETWORK)
    }

    val contentView = findViewById<View>(android.R.id.content)
    ViewCompat.setOnApplyWindowInsetsListener(contentView) { view, windowInsets ->
      val insets = windowInsets.getInsets(
        WindowInsetsCompat.Type.systemBars() or
          WindowInsetsCompat.Type.displayCutout() or
          WindowInsetsCompat.Type.ime()
      )
      view.setPadding(insets.left, insets.top, insets.right, insets.bottom)
      WindowInsetsCompat.CONSUMED
    }
    ViewCompat.requestApplyInsets(contentView)

    onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
      override fun handleOnBackPressed() {
        val webView = activeWebView
        if (webView == null) {
          moveTaskToBack(true)
          return
        }
        webView.evaluateJavascript(
          "(function(){try{return Boolean(window.__pocketrisuHandleBack&&window.__pocketrisuHandleBack());}catch(e){return false;}})()"
        ) { raw ->
          if (raw == "true") {
            return@evaluateJavascript
          }
          if (webView.canGoBack()) {
            webView.goBack()
            return@evaluateJavascript
          }
          moveTaskToBack(true)
        }
      }
    })
  }

  override fun onWebViewCreate(webView: WebView) {
    super.onWebViewCreate(webView)
    activeWebView = webView
    hardenWebViewSettings(webView.settings)
    webView.setDownloadListener { url, userAgent, contentDisposition, mimetype, _ ->
      val pageUrl = webView.url ?: activeWebView?.url
      // Only the active loopback bridge origin may download: the cookie jar is
      // per host (127.0.0.1), so any other port would receive every backend's
      // session cookies.
      if (!isBridgeOrigin(url, pageUrl)) {
        Toast.makeText(applicationContext, "Blocked untrusted download URL", Toast.LENGTH_SHORT).show()
        return@setDownloadListener
      }
      val cookie = CookieManager.getInstance().getCookie(url)
      val download = {
        try {
          if (!downloadExecutor.isShutdown) {
            downloadExecutor.execute {
              saveHttpDownload(url, userAgent, contentDisposition, mimetype, cookie)
            }
          }
        } catch (_: java.util.concurrent.RejectedExecutionException) {
          // Activity is being destroyed; drop the download.
        }
        Unit
      }
      if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q &&
        ContextCompat.checkSelfPermission(this, Manifest.permission.WRITE_EXTERNAL_STORAGE) != PackageManager.PERMISSION_GRANTED
      ) {
        pendingDownloads.add(download)
        if (pendingDownloads.size == 1) storagePermission.launch(Manifest.permission.WRITE_EXTERNAL_STORAGE)
      } else {
        download()
      }
    }
  }

  @Suppress("DEPRECATION")
  private fun hardenWebViewSettings(settings: WebSettings) {
    settings.allowFileAccess = false
    settings.allowFileAccessFromFileURLs = false
    settings.allowUniversalAccessFromFileURLs = false
    settings.setGeolocationEnabled(false)
    settings.mixedContentMode = WebSettings.MIXED_CONTENT_NEVER_ALLOW
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
      settings.safeBrowsingEnabled = true
    }
  }

  override fun onDestroy() {
    activeWebView = null
    downloadExecutor.shutdown()
    super.onDestroy()
  }

  private fun saveHttpDownload(
    url: String,
    userAgent: String?,
    contentDisposition: String?,
    mimetype: String?,
    cookie: String?,
  ) {
    var conn: HttpURLConnection? = null
    try {
      val (opened, finalUrl) = openFollowingSafeRedirects(url, userAgent, cookie)
      conn = opened
      requireSuccessStatus(conn.responseCode)
      val maxBytes = maxDownloadBytesForUrl(finalUrl)
      val declaredLength = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
        conn.contentLengthLong
      } else {
        conn.contentLength.toLong()
      }
      if (declaredLength > maxBytes) {
        throw IllegalStateException("Download exceeds maximum allowed size ($maxBytes bytes)")
      }
      val headerDisposition = conn.getHeaderField("Content-Disposition") ?: contentDisposition
      val rawMime = (conn.contentType ?: mimetype ?: "application/octet-stream")
        .substringBefore(';')
        .trim()
        .ifEmpty { "application/octet-stream" }
      val fileName = resolveDownloadFileName(finalUrl, headerDisposition, rawMime)

      conn.inputStream.use { input ->
        writeToDownloads(input, fileName, rawMime, maxBytes)
      }

      runOnUiThread {
        Toast.makeText(applicationContext, "Saved to Downloads: $fileName", Toast.LENGTH_LONG).show()
      }
    } catch (err: Exception) {
      runOnUiThread {
        Toast.makeText(
          applicationContext,
          "Download failed: ${err.message ?: "unknown error"}",
          Toast.LENGTH_LONG,
        ).show()
      }
    } finally {
      conn?.disconnect()
    }
  }

  private fun writeToDownloads(
    input: InputStream,
    fileName: String,
    mimeType: String,
    maxBytes: Long,
  ) {
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
      val values = ContentValues().apply {
        put(MediaStore.Downloads.DISPLAY_NAME, fileName)
        put(MediaStore.Downloads.MIME_TYPE, mimeType)
        put(MediaStore.Downloads.IS_PENDING, 1)
      }
      val resolver = contentResolver
      val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
        ?: throw IllegalStateException("Failed to create Downloads entry")
      try {
        resolver.openOutputStream(uri)?.use { output ->
          copyWithLimit(input, output, maxBytes)
        } ?: throw IllegalStateException("Failed to open Downloads output stream")
        val completed = ContentValues().apply {
          put(MediaStore.Downloads.IS_PENDING, 0)
        }
        if (resolver.update(uri, completed, null, null) != 1) {
          throw IllegalStateException("Failed to complete Downloads entry")
        }
      } catch (err: Exception) {
        resolver.delete(uri, null, null)
        throw err
      }
      return
    }

    @Suppress("DEPRECATION")
    val dir = Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS)
    if (!dir.isDirectory && !dir.mkdirs()) throw IllegalStateException("Failed to create Downloads directory")
    val target = uniqueDownloadFile(dir, fileName)
    try {
      FileOutputStream(target).use { output ->
        copyWithLimit(input, output, maxBytes)
      }
    } catch (err: Exception) {
      target.delete()
      throw err
    }
    MediaScannerConnection.scanFile(applicationContext, arrayOf(target.path), arrayOf(mimeType), null)
  }

  private fun resolveDownloadFileName(
    url: String,
    contentDisposition: String?,
    mimeType: String,
  ): String {
    if (!contentDisposition.isNullOrBlank()) {
      val rfc5987 = Regex("""filename\*\s*=\s*UTF-8''([^;\s]+)""", RegexOption.IGNORE_CASE)
        .find(contentDisposition)
        ?.groupValues
        ?.getOrNull(1)
      if (!rfc5987.isNullOrBlank()) {
        val decoded = sanitizeDownloadName(Uri.decode(rfc5987))
        if (decoded.isNotEmpty() && decoded != "download.bin") {
          return decoded
        }
      }

      val plainMatch = Regex("""(?:^|;)\s*filename\s*=\s*(?:"([^"]*)"|([^;\s]+))""", RegexOption.IGNORE_CASE)
        .find(contentDisposition)
      val plainRaw = plainMatch?.groupValues?.getOrNull(1)?.takeIf { it.isNotEmpty() }
        ?: plainMatch?.groupValues?.getOrNull(2)?.takeIf { it.isNotEmpty() }
      if (!plainRaw.isNullOrBlank()) {
        val sanitized = sanitizeDownloadName(plainRaw)
        if (sanitized.isNotEmpty() && sanitized != "download.bin") {
          return sanitized
        }
      }
    }
    return sanitizeDownloadName(URLUtil.guessFileName(url, contentDisposition, mimeType))
  }

}

internal const val MAX_STAGED_DOWNLOAD_BYTES: Long = 256L * 1024L * 1024L
internal const val MAX_BACKEND_DOWNLOAD_BYTES: Long = 2L * 1024L * 1024L * 1024L
internal const val MAX_DOWNLOAD_FILENAME_BYTES: Int = 180
internal const val MAX_PRESERVED_EXT_BYTES: Int = 32

internal fun parseHttpUrl(raw: String?): URL? {
  if (raw.isNullOrBlank()) return null
  if (raw.any { it.code < 0x20 || it.code == 0x7f }) return null
  val trimmed = raw.trim()
  val parsed = try {
    URL(trimmed)
  } catch (_: Exception) {
    return null
  }
  if (!parsed.protocol.equals("http", ignoreCase = true) &&
    !parsed.protocol.equals("https", ignoreCase = true)
  ) {
    return null
  }
  if (parsed.host.isNullOrBlank() || parsed.host.any { it.isWhitespace() || it == '\\' }) {
    return null
  }
  if (parsed.userInfo != null) return null
  if (parsed.port == 0) return null
  return parsed
}

internal fun effectivePort(url: URL): Int {
  if (url.port != -1) return url.port
  return if (url.protocol.equals("https", ignoreCase = true)) 443 else 80
}

internal fun isSameOrigin(a: URL, b: URL): Boolean {
  return a.protocol.equals(b.protocol, ignoreCase = true) &&
    a.host.equals(b.host, ignoreCase = true) &&
    effectivePort(a) == effectivePort(b)
}

internal fun isLoopbackHost(host: String?): Boolean {
  return host.equals("127.0.0.1", ignoreCase = true) ||
    host.equals("localhost", ignoreCase = true)
}

internal fun isAllowedDownloadUrl(downloadUrl: String?, activePageUrl: String?): Boolean {
  val dl = parseHttpUrl(downloadUrl) ?: return false
  val active = parseHttpUrl(activePageUrl) ?: return false
  if (isSameOrigin(dl, active)) return true
  return dl.protocol.equals(active.protocol, ignoreCase = true) &&
    isLoopbackHost(dl.host) &&
    isLoopbackHost(active.host) &&
    effectivePort(dl) == effectivePort(active)
}

internal fun isBridgeOrigin(target: String?, pageUrl: String?): Boolean {
  val parsed = parseHttpUrl(target) ?: return false
  return parsed.protocol.equals("http", ignoreCase = true) &&
    isLoopbackHost(parsed.host) &&
    isAllowedDownloadUrl(target, pageUrl)
}

internal fun resolveSafeRedirectUrl(originUrl: URL, currentUrl: URL, location: String?): URL {
  if (location.isNullOrBlank() || location.any { it.code < 0x20 || it.code == 0x7f }) {
    throw IllegalStateException("Redirect missing valid Location")
  }
  val candidate = try {
    URL(currentUrl, location.trim())
  } catch (err: Exception) {
    throw IllegalStateException("Invalid redirect Location: ${err.message}")
  }
  val nextUrl = parseHttpUrl(candidate.toString())
    ?: throw IllegalStateException("Unsupported redirect URL")
  if (!isSameOrigin(originUrl, nextUrl)) {
    throw IllegalStateException(
      "Cross-origin redirect blocked: ${nextUrl.protocol}://${nextUrl.host}:${effectivePort(nextUrl)}"
    )
  }
  return nextUrl
}

internal fun requireSuccessStatus(statusCode: Int) {
  if (statusCode !in 200..299) {
    throw IllegalStateException("HTTP $statusCode")
  }
}

internal fun maxDownloadBytesForUrl(downloadUrl: String): Long {
  val parsed = parseHttpUrl(downloadUrl) ?: return MAX_STAGED_DOWNLOAD_BYTES
  return if (parsed.path.startsWith("/__client/download/")) {
    MAX_STAGED_DOWNLOAD_BYTES
  } else {
    MAX_BACKEND_DOWNLOAD_BYTES
  }
}

internal fun openFollowingSafeRedirects(
  initialUrl: String,
  userAgent: String?,
  cookie: String?,
): Pair<HttpURLConnection, String> {
  val originUrl = parseHttpUrl(initialUrl)
    ?: throw IllegalStateException("Unsupported download URL")
  var currentUrl = originUrl
  for (hop in 0..5) {
    val conn = (currentUrl.openConnection() as HttpURLConnection).apply {
      instanceFollowRedirects = false
      connectTimeout = 15_000
      readTimeout = 300_000
      // Only the staged-download route consumes its token on fetch.
      if (currentUrl.path.startsWith("/__client/download/")) {
        setRequestProperty("X-PocketRisu-Consume", "1")
      }
      if (!cookie.isNullOrEmpty() && isSameOrigin(originUrl, currentUrl)) {
        setRequestProperty("Cookie", cookie)
      }
      if (!userAgent.isNullOrEmpty()) {
        setRequestProperty("User-Agent", userAgent)
      }
    }
    val code = try {
      conn.responseCode
    } catch (err: Exception) {
      conn.disconnect()
      throw err
    }
    if (code in 300..399 && code != HttpURLConnection.HTTP_NOT_MODIFIED) {
      val location = conn.getHeaderField("Location")
      conn.disconnect()
      currentUrl = resolveSafeRedirectUrl(originUrl, currentUrl, location)
      continue
    }
    if (code !in 200..299) {
      conn.disconnect()
      requireSuccessStatus(code)
    }
    return conn to currentUrl.toString()
  }
  throw IllegalStateException("Too many redirects")
}

internal fun copyWithLimit(input: InputStream, output: OutputStream, maxBytes: Long): Long {
  val buffer = ByteArray(64 * 1024)
  var total = 0L
  while (true) {
    val read = input.read(buffer)
    if (read <= 0) break
    total += read.toLong()
    if (total > maxBytes) {
      throw IllegalStateException("Download exceeds maximum allowed size ($maxBytes bytes)")
    }
    output.write(buffer, 0, read)
  }
  return total
}

internal fun truncateUtf8Bytes(value: String, maxBytes: Int): String {
  if (maxBytes <= 0) return ""
  val out = StringBuilder()
  var used = 0
  var idx = 0
  while (idx < value.length) {
    val cp = value.codePointAt(idx)
    val charCount = Character.charCount(cp)
    val slice = value.substring(idx, idx + charCount)
    val byteLen = slice.toByteArray(Charsets.UTF_8).size
    if (used + byteLen > maxBytes) break
    out.append(slice)
    used += byteLen
    idx += charCount
  }
  return out.toString()
}

internal fun sanitizeDownloadName(raw: String): String {
  val leaf = raw.substringAfterLast('/').substringAfterLast('\\')
  val cleaned = leaf.map { ch ->
    if (ch.code < 0x20 || ch.code == 0x7f || ch.isISOControl() || ch in charArrayOf('<', '>', ':', '"', '/', '\\', '|', '?', '*')) {
      '_'
    } else {
      ch
    }
  }.joinToString("").replace(Regex("_+"), "_").trim().trimEnd('.', ' ').trim()
  if (cleaned.isEmpty() || cleaned == "." || cleaned == "..") {
    return "download.bin"
  }
  if (cleaned.toByteArray(Charsets.UTF_8).size <= MAX_DOWNLOAD_FILENAME_BYTES) {
    return cleaned
  }
  val dotIdx = cleaned.lastIndexOf('.')
  val bounded = if (dotIdx > 0) {
    val stem = cleaned.substring(0, dotIdx)
    val ext = cleaned.substring(dotIdx)
    val extBytes = ext.toByteArray(Charsets.UTF_8).size
    if (extBytes in 1..MAX_PRESERVED_EXT_BYTES && extBytes < MAX_DOWNLOAD_FILENAME_BYTES) {
      val truncatedStem = truncateUtf8Bytes(stem, MAX_DOWNLOAD_FILENAME_BYTES - extBytes)
        .trimEnd('.', ' ')
      val safeStem = if (truncatedStem.isEmpty() || truncatedStem == "." || truncatedStem == "..") {
        "download"
      } else {
        truncatedStem
      }
      "$safeStem$ext"
    } else {
      truncateUtf8Bytes(cleaned, MAX_DOWNLOAD_FILENAME_BYTES).trimEnd('.', ' ')
    }
  } else {
    truncateUtf8Bytes(cleaned, MAX_DOWNLOAD_FILENAME_BYTES).trimEnd('.', ' ')
  }
  return if (bounded.isEmpty() || bounded == "." || bounded == "..") "download.bin" else bounded
}

internal fun uniqueDownloadFile(dir: File, fileName: String): File {
  val safeName = sanitizeDownloadName(fileName)
  val initial = File(dir, safeName)
  if (initial.createNewFile()) return initial
  val dotIdx = safeName.lastIndexOf('.')
  val stem = if (dotIdx > 0) safeName.substring(0, dotIdx) else safeName
  val ext = if (dotIdx > 0) safeName.substring(dotIdx) else ""
  for (idx in 1..9999) {
    val candidate = File(dir, "$stem ($idx)$ext")
    if (candidate.createNewFile()) return candidate
  }
  val uuidCandidate = File(dir, "$stem-${UUID.randomUUID().toString().replace("-", "")}$ext")
  if (uuidCandidate.createNewFile()) return uuidCandidate
  throw IllegalStateException("Too many files named $safeName")
}
