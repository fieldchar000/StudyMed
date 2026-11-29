package com.studymed.app

import android.app.Activity
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInstaller
import android.os.Build
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.io.File
import java.net.HttpURLConnection
import java.net.URL
import kotlin.concurrent.thread

@InvokeArg
class UrlArgs {
  var url: String = ""
}

@InvokeArg
class PathArgs {
  var path: String = ""
}

/**
 * The phone app's self-update (src/lib/updater.ts): reads the latest GitHub release,
 * downloads its APK and hands it to Android's package installer. Android only accepts
 * an update signed with the same key as the installed app.
 */
@TauriPlugin
class ApkUpdaterPlugin(private val activity: Activity) : Plugin(activity) {

  private fun open(start: String): HttpURLConnection {
    var url = URL(start)
    repeat(6) {
      val c = url.openConnection() as HttpURLConnection
      c.instanceFollowRedirects = false
      c.connectTimeout = 15000
      c.readTimeout = 60000
      c.setRequestProperty("User-Agent", "StudyMed-Android")
      val code = c.responseCode
      if (code in 300..399) {
        val next = c.getHeaderField("Location") ?: throw Exception("Bad redirect")
        c.disconnect()
        url = URL(url, next)
        return@repeat
      }
      if (code != 200) {
        c.disconnect()
        throw Exception("GitHub answered $code")
      }
      return c
    }
    throw Exception("Too many redirects")
  }

  @Command
  fun fetch(invoke: Invoke) {
    val args = invoke.parseArgs(UrlArgs::class.java)
    thread {
      try {
        val c = open(args.url)
        val text = c.inputStream.bufferedReader().use { it.readText() }
        val r = JSObject()
        r.put("text", text)
        invoke.resolve(r)
      } catch (e: Exception) {
        invoke.reject(e.message ?: "No connection")
      }
    }
  }

  @Command
  fun download(invoke: Invoke) {
    val args = invoke.parseArgs(UrlArgs::class.java)
    thread {
      try {
        val dir = File(activity.cacheDir, "updates")
        dir.mkdirs()
        dir.listFiles()?.forEach { it.delete() }
        val f = File(dir, "StudyMed-update.apk")
        val c = open(args.url)
        c.inputStream.use { inp -> f.outputStream().use { out -> inp.copyTo(out) } }
        val r = JSObject()
        r.put("path", f.absolutePath)
        invoke.resolve(r)
      } catch (e: Exception) {
        invoke.reject(e.message ?: "Download failed")
      }
    }
  }

  @Command
  fun install(invoke: Invoke) {
    val args = invoke.parseArgs(PathArgs::class.java)
    try {
      val f = File(args.path)
      if (!f.isFile) throw Exception("The downloaded update is missing")
      val installer = activity.packageManager.packageInstaller
      val params = PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL)
      params.setAppPackageName(activity.packageName)
      // Android 12+: once StudyMed installed itself, later updates need no tap.
      if (Build.VERSION.SDK_INT >= 31) {
        params.setRequireUserAction(PackageInstaller.SessionParams.USER_ACTION_NOT_REQUIRED)
      }
      val id = installer.createSession(params)
      installer.openSession(id).use { session ->
        session.openWrite("base.apk", 0, f.length()).use { out ->
          f.inputStream().use { it.copyTo(out) }
          session.fsync(out)
        }
        val intent = Intent(activity, InstallReceiver::class.java)
        val flags = PendingIntent.FLAG_UPDATE_CURRENT or (if (Build.VERSION.SDK_INT >= 31) PendingIntent.FLAG_MUTABLE else 0)
        val pending = PendingIntent.getBroadcast(activity, id, intent, flags)
        session.commit(pending.intentSender)
      }
      invoke.resolve(JSObject())
    } catch (e: Exception) {
      invoke.reject(e.message ?: "Install failed")
    }
  }
}

/** Shows Android's "update this app?" screen when the installer needs the user to confirm. */
class InstallReceiver : BroadcastReceiver() {
  override fun onReceive(context: Context, intent: Intent) {
    if (intent.getIntExtra(PackageInstaller.EXTRA_STATUS, -999) != PackageInstaller.STATUS_PENDING_USER_ACTION) return
    val confirm: Intent? =
      if (Build.VERSION.SDK_INT >= 33) intent.getParcelableExtra(Intent.EXTRA_INTENT, Intent::class.java)
      else @Suppress("DEPRECATION") intent.getParcelableExtra(Intent.EXTRA_INTENT)
    confirm?.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
    if (confirm != null) context.startActivity(confirm)
  }
}
