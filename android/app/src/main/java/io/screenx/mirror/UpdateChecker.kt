package io.screenx.mirror

import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import org.json.JSONArray
import java.net.HttpURLConnection
import java.net.URI

/**
 * Notification-only GitHub Releases update checker (zero AndroidX, zero auto-download).
 * Strictly reports whether a newer Android APK release exists so the user decides whether to update.
 */
object UpdateChecker {
    private const val RELEASES_API_URL =
        "https://api.github.com/repos/zh6xk/screenx/releases?per_page=15"
    const val RELEASES_PAGE_URL = "https://github.com/zh6xk/screenx/releases/latest"
    private const val CONNECT_TIMEOUT_MS = 5000
    private const val READ_TIMEOUT_MS = 5000
    private val SEMVER_REGEX = Regex("""(\d+)\.(\d+)\.(\d+)""")

    data class UpdateInfo(
        val version: String,
        val releaseUrl: String,
        val apkUrl: String?
    )

    sealed class CheckResult {
        data class Available(val info: UpdateInfo) : CheckResult()
        data class UpToDate(val currentVersion: String) : CheckResult()
        data class Error(val message: String) : CheckResult()
    }

    fun getCurrentVersionName(context: Context): String {
        return runCatching {
            val info = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                context.packageManager.getPackageInfo(
                    context.packageName,
                    PackageManager.PackageInfoFlags.of(0)
                )
            } else {
                @Suppress("DEPRECATION")
                context.packageManager.getPackageInfo(context.packageName, 0)
            }
            info.versionName?.trim().orEmpty().ifEmpty { "0.3.0" }
        }.getOrDefault("0.3.0")
    }

    fun parseSemver(raw: String): Triple<Int, Int, Int>? {
        val m = SEMVER_REGEX.find(raw.trim().removePrefix("v").removePrefix("V")) ?: return null
        val maj = m.groupValues[1].toIntOrNull() ?: return null
        val min = m.groupValues[2].toIntOrNull() ?: return null
        val pat = m.groupValues[3].toIntOrNull() ?: return null
        return Triple(maj, min, pat)
    }

    fun isNewer(current: String, candidate: String): Boolean {
        val cur = parseSemver(current) ?: return false
        val cand = parseSemver(candidate) ?: return false
        if (cand.first != cur.first) return cand.first > cur.first
        if (cand.second != cur.second) return cand.second > cur.second
        return cand.third > cur.third
    }

    fun checkLatest(currentVersion: String): CheckResult {
        var conn: HttpURLConnection? = null
        return try {
            val url = URI(RELEASES_API_URL).toURL()
            conn = (url.openConnection() as HttpURLConnection).apply {
                requestMethod = "GET"
                connectTimeout = CONNECT_TIMEOUT_MS
                readTimeout = READ_TIMEOUT_MS
                setRequestProperty("Accept", "application/vnd.github+json")
                setRequestProperty("User-Agent", "ScreenX-Android/$currentVersion")
            }
            val code = conn.responseCode
            if (code !in 200..299) {
                return CheckResult.Error("HTTP $code")
            }
            val body = conn.inputStream.bufferedReader(Charsets.UTF_8).use { it.readText() }
            parseReleasesJson(currentVersion, body)
        } catch (t: Throwable) {
            CheckResult.Error(t.message ?: t.javaClass.simpleName)
        } finally {
            runCatching { conn?.disconnect() }
        }
    }

    private fun parseReleasesJson(currentVersion: String, body: String): CheckResult {
        val arr = JSONArray(body)
        var best: UpdateInfo? = null

        for (i in 0 until arr.length()) {
            val rel = arr.optJSONObject(i) ?: continue
            if (rel.optBoolean("draft", false) || rel.optBoolean("prerelease", false)) continue

            val tag = rel.optString("tag_name", "").trim()
            val rawHtmlUrl = rel.optString("html_url", RELEASES_PAGE_URL).trim()
            val htmlUrl = if (rawHtmlUrl.startsWith("https://")) rawHtmlUrl else RELEASES_PAGE_URL
            val assets = rel.optJSONArray("assets")

            var apkUrl: String? = null
            var apkName = ""
            if (assets != null) {
                for (j in 0 until assets.length()) {
                    val a = assets.optJSONObject(j) ?: continue
                    val name = a.optString("name", "")
                    val dlUrl = a.optString("browser_download_url", "")
                    if (name.endsWith(".apk", ignoreCase = true) && dlUrl.startsWith("https://")) {
                        apkUrl = dlUrl
                        apkName = name
                        break
                    }
                }
            }

            // Ignore PC-only releases (no APK asset and not an android-* tag).
            val isAndroidTag = tag.startsWith("android-", ignoreCase = true)
            if (apkUrl == null && !isAndroidTag) continue

            val candidateRaw = when {
                isAndroidTag -> tag.replaceFirst(Regex("^android-v?", RegexOption.IGNORE_CASE), "")
                apkName.isNotEmpty() && parseSemver(apkName) != null -> apkName
                else -> tag
            }
            val parsed = parseSemver(candidateRaw) ?: continue
            val cleanVersion = "${parsed.first}.${parsed.second}.${parsed.third}"

            if (isNewer(currentVersion, cleanVersion)) {
                val curBest = best
                if (curBest == null || isNewer(curBest.version, cleanVersion)) {
                    best = UpdateInfo(
                        version = cleanVersion,
                        releaseUrl = htmlUrl,
                        apkUrl = apkUrl
                    )
                }
            }
        }

        return if (best != null) {
            CheckResult.Available(best)
        } else {
            CheckResult.UpToDate(currentVersion)
        }
    }
}
