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
import java.net.HttpURLConnection
import java.net.URL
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
    webView.setDownloadListener { url, userAgent, contentDisposition, mimetype, _ ->
      if (!url.startsWith("http://") && !url.startsWith("https://")) {
        return@setDownloadListener
      }
      // Only the active loopback bridge origin may download: the cookie jar is
      // per host (127.0.0.1), so any other port would receive every backend's
      // session cookies.
      if (!isBridgeOrigin(url, webView.url)) {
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

  override fun onDestroy() {
    activeWebView = null
    downloadExecutor.shutdown()
    super.onDestroy()
  }

  private fun effectivePort(url: URL): Int {
    if (url.port != -1) return url.port
    return if (url.protocol.equals("https", ignoreCase = true)) 443 else 80
  }

  private fun isSameOrigin(a: URL, b: URL): Boolean {
    return a.protocol.equals(b.protocol, ignoreCase = true) &&
      a.host.equals(b.host, ignoreCase = true) &&
      effectivePort(a) == effectivePort(b)
  }

  private fun isBridgeOrigin(target: String, pageUrl: String?): Boolean {
    if (pageUrl.isNullOrEmpty()) return false
    return try {
      val t = URL(target)
      val p = URL(pageUrl)
      val loopback = t.host.equals("127.0.0.1") || t.host.equals("localhost", ignoreCase = true)
      loopback && isSameOrigin(t, p)
    } catch (_: Exception) {
      false
    }
  }

  private fun openFollowingSafeRedirects(
    initialUrl: String,
    userAgent: String?,
    cookie: String?,
  ): Pair<HttpURLConnection, String> {
    val originUrl = URL(initialUrl)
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
      val code = conn.responseCode
      if (code in 300..399 && code != HttpURLConnection.HTTP_NOT_MODIFIED) {
        val location = conn.getHeaderField("Location")
        conn.disconnect()
        if (location.isNullOrBlank()) {
          throw IllegalStateException("Redirect without Location (HTTP $code)")
        }
        val nextUrl = URL(currentUrl, location)
        if (!nextUrl.protocol.equals("http", ignoreCase = true) &&
          !nextUrl.protocol.equals("https", ignoreCase = true)
        ) {
          throw IllegalStateException("Unsupported redirect scheme: ${nextUrl.protocol}")
        }
        // Every legitimate download stays on the bridge origin; a redirect
        // elsewhere would bypass the WebView navigation allowlist and save an
        // arbitrary file into Downloads.
        if (!isSameOrigin(originUrl, nextUrl)) {
          throw IllegalStateException("Cross-origin download redirect refused")
        }
        currentUrl = nextUrl
        continue
      }
      return conn to currentUrl.toString()
    }
    throw IllegalStateException("Too many redirects")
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
      val code = conn.responseCode
      if (code !in 200..299) {
        throw IllegalStateException("HTTP $code")
      }
      val headerDisposition = conn.getHeaderField("Content-Disposition") ?: contentDisposition
      val rawMime = (conn.contentType ?: mimetype ?: "application/octet-stream")
        .substringBefore(';')
        .trim()
        .ifEmpty { "application/octet-stream" }
      val fileName = resolveDownloadFileName(finalUrl, headerDisposition, rawMime)

      conn.inputStream.use { input ->
        writeToDownloads(input, fileName, rawMime)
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

  private fun writeToDownloads(input: InputStream, fileName: String, mimeType: String) {
    val buffer = ByteArray(64 * 1024)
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
          while (true) {
            val read = input.read(buffer)
            if (read <= 0) break
            output.write(buffer, 0, read)
          }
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
        while (true) {
          val read = input.read(buffer)
          if (read <= 0) break
          output.write(buffer, 0, read)
        }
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

internal fun truncateFilenameUtf8(name: String, maxBytes: Int = 200): String {
  if (name.toByteArray(Charsets.UTF_8).size <= maxBytes) {
    return name
  }
  val dotIdx = name.lastIndexOf('.')
  val (stem, ext) = if (dotIdx > 0 && name.substring(dotIdx).toByteArray(Charsets.UTF_8).size <= 32) {
    name.substring(0, dotIdx) to name.substring(dotIdx)
  } else {
    name to ""
  }
  val extBytes = ext.toByteArray(Charsets.UTF_8).size
  val stemBudget = (maxBytes - extBytes).coerceAtLeast(0)
  val sb = StringBuilder()
  var usedBytes = 0
  var i = 0
  while (i < stem.length) {
    val cp = stem.codePointAt(i)
    val charCount = Character.charCount(cp)
    val chunk = stem.substring(i, i + charCount)
    val chunkBytes = chunk.toByteArray(Charsets.UTF_8).size
    if (usedBytes + chunkBytes > stemBudget) {
      break
    }
    sb.append(chunk)
    usedBytes += chunkBytes
    i += charCount
  }
  val truncatedStem = sb.toString().trimEnd('.', ' ')
  return if (truncatedStem.isEmpty()) {
    if (ext.isEmpty()) "download.bin" else "download$ext"
  } else {
    "$truncatedStem$ext"
  }
}

internal fun sanitizeDownloadName(raw: String): String {
  val leaf = raw.substringAfterLast('/').substringAfterLast('\\')
  val cleaned = leaf.map { ch ->
    if (ch.code < 0x20 || ch.code == 0x7F || ch.isISOControl() || ch in "<>:\"/\\|?*") {
      '_'
    } else {
      ch
    }
  }.joinToString("").trim().trimEnd('.', ' ').trim()
  if (cleaned.isEmpty() || cleaned == "." || cleaned == "..") {
    return "download.bin"
  }
  return truncateFilenameUtf8(cleaned, 200)
}

internal fun uniqueDownloadFile(dir: File, fileName: String): File {
  val initial = File(dir, fileName)
  if (initial.createNewFile()) return initial
  val dotIdx = fileName.lastIndexOf('.')
  val stem = if (dotIdx > 0) fileName.substring(0, dotIdx) else fileName
  val ext = if (dotIdx > 0) fileName.substring(dotIdx) else ""
  for (idx in 1..9999) {
    val candidate = File(dir, "$stem ($idx)$ext")
    if (candidate.createNewFile()) return candidate
  }
  throw IllegalStateException("Too many files named $fileName")
}
