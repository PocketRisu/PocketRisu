package com.pocketrisu.app

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class DownloadFileTest {
  @get:Rule val folder = TemporaryFolder()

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

  @Test fun sanitizesControlCharactersAndTrailingDotsSpaces() {
    assertEquals("evil_name_.bin", sanitizeDownloadName("../../evil:name?.bin"))
    assertEquals("a_b.bin", sanitizeDownloadName("a\u007Fb.bin"))
    assertEquals("export.risup", sanitizeDownloadName("  export.risup. .  "))
    assertEquals("foo", sanitizeDownloadName("foo. . "))
    assertEquals("download.bin", sanitizeDownloadName(" . . "))
    assertEquals("download.bin", sanitizeDownloadName(".."))
  }

  @Test fun truncatesLongUtf8NamesWithoutSplittingCodepointsOrExtension() {
    val longKorean = "가".repeat(90) + ".charx"
    val truncatedKorean = sanitizeDownloadName(longKorean)
    assertTrue(truncatedKorean.toByteArray(Charsets.UTF_8).size <= 200)
    assertTrue(truncatedKorean.endsWith(".charx"))

    val longEmoji = "😀".repeat(60) + ".bin"
    val truncatedEmoji = sanitizeDownloadName(longEmoji)
    assertTrue(truncatedEmoji.toByteArray(Charsets.UTF_8).size <= 200)
    assertTrue(truncatedEmoji.endsWith(".bin"))
    // Ensure valid UTF-16 surrogates (no unpaired high/low surrogates)
    assertEquals(truncatedEmoji, String(truncatedEmoji.toByteArray(Charsets.UTF_8), Charsets.UTF_8))
  }
}
