package io.iterform.ariadne

import android.annotation.SuppressLint
import android.app.Activity
import android.content.Intent
import android.graphics.Color
import android.net.Uri
import android.os.Bundle
import android.view.Gravity
import android.view.View
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.Button
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import java.io.File
import java.net.HttpURLConnection
import java.net.URL
import java.security.SecureRandom

class MainActivity : Activity() {
    private val port = 18491
    private val fileChooserReq = 1001

    private var daemon: Process? = null
    private var webView: WebView? = null
    private var rootLayout: FrameLayout? = null
    private var fileCallback: ValueCallback<Array<Uri>>? = null
    private var token: String = ""

    @Volatile
    private var destroyed = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val root = FrameLayout(this).apply {
            setBackgroundColor(Color.parseColor("#050811"))
        }
        rootLayout = root
        setContentView(root)
        showSplash("Starting Ariadne…")
        startDaemonAndLoad()
    }

    private fun generateToken(): String {
        val bytes = ByteArray(32)
        SecureRandom().nextBytes(bytes)
        return bytes.joinToString("") { "%02x".format(it) }
    }

    private fun ensureHomeConfig(homeDir: File) {
        File(homeDir, "logs").mkdirs()
        File(homeDir, "state").mkdirs()
        val cfg = File(homeDir, "config.yaml")
        if (!cfg.exists()) {
            cfg.writeText(
                """
                # Ariadne Android starter config.
                # Tap Providers in the app to switch to OpenRouter, OpenAI, or a LAN GPU box.
                model:
                  base_url: http://127.0.0.1:8080/v1
                  name: ""
                  api_key: ""

                agent:
                  max_turns: 40

                mcp_servers:
                  mazemaker:
                    enabled: false
                """.trimIndent() + "\n"
            )
        }
    }

    private fun startDaemonAndLoad() {
        daemon?.destroy()
        daemon = null
        token = generateToken()

        val homeDir = File(filesDir, "ariadne")
        ensureHomeConfig(homeDir)
        val logFile = File(homeDir, "logs/android-daemon.log")
        val bin = File(applicationInfo.nativeLibraryDir, "libariadne.so")

        Thread {
            if (!bin.exists()) {
                runOnUiThread {
                    if (!destroyed) showError("Missing embedded binary: ${bin.absolutePath}")
                }
                return@Thread
            }
            try {
                val pb = ProcessBuilder(
                    bin.absolutePath,
                    "--home", homeDir.absolutePath,
                    "--serve", "127.0.0.1:$port",
                    "--serve-key", token
                )
                pb.directory(homeDir)
                pb.environment()["HOME"] = filesDir.absolutePath
                pb.environment()["TMPDIR"] = cacheDir.absolutePath
                pb.redirectErrorStream(true)
                pb.redirectOutput(ProcessBuilder.Redirect.to(logFile))
                val proc = pb.start()
                daemon = proc

                val deadline = System.currentTimeMillis() + 10_000L
                var ready = false
                while (!destroyed && System.currentTimeMillis() < deadline) {
                    if (!proc.isAlive) {
                        val tail = readLogTail(logFile)
                        runOnUiThread {
                            if (!destroyed) {
                                showError("Ariadne exited early (code ${proc.exitValue()}).\n\n$tail")
                            }
                        }
                        return@Thread
                    }
                    if (checkHealth()) {
                        ready = true
                        break
                    }
                    Thread.sleep(100)
                }

                if (!ready) {
                    val tail = readLogTail(logFile)
                    runOnUiThread {
                        if (!destroyed) {
                            showError("Timed out waiting for local server on 127.0.0.1:$port.\n\n$tail")
                        }
                    }
                    return@Thread
                }

                runOnUiThread {
                    if (!destroyed) openWebView("http://127.0.0.1:$port/#token=$token")
                }
            } catch (t: Throwable) {
                val tail = readLogTail(logFile)
                runOnUiThread {
                    if (!destroyed) showError("Failed to start Ariadne: ${t.message}\n\n$tail")
                }
            }
        }.start()
    }

    private fun checkHealth(): Boolean {
        return try {
            val conn = (URL("http://127.0.0.1:$port/health").openConnection() as HttpURLConnection)
            conn.connectTimeout = 500
            conn.readTimeout = 500
            conn.requestMethod = "GET"
            val code = conn.responseCode
            conn.disconnect()
            code == 200
        } catch (_: Throwable) {
            false
        }
    }

    private fun readLogTail(file: File): String {
        return try {
            if (!file.exists()) "(no daemon log yet)"
            else file.readLines().takeLast(40).joinToString("\n")
        } catch (t: Throwable) {
            "(could not read log: ${t.message})"
        }
    }

    private fun showSplash(text: String) {
        val root = rootLayout ?: return
        root.removeAllViews()
        val tv = TextView(this).apply {
            this.text = text
            setTextColor(Color.parseColor("#22d3ee"))
            textSize = 18f
            gravity = Gravity.CENTER
        }
        root.addView(
            tv,
            FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
        )
    }

    private fun showError(message: String) {
        val root = rootLayout ?: return
        root.removeAllViews()
        val box = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(48, 96, 48, 48)
        }
        val title = TextView(this).apply {
            text = "Ariadne failed to start"
            setTextColor(Color.parseColor("#fb7185"))
            textSize = 19f
        }
        val scroll = ScrollView(this).apply {
            setPadding(0, 24, 0, 24)
        }
        val body = TextView(this).apply {
            text = message
            setTextColor(Color.parseColor("#e2e8f0"))
            textSize = 12f
        }
        scroll.addView(body)
        val retry = Button(this).apply {
            text = "Retry"
            setOnClickListener {
                showSplash("Restarting Ariadne…")
                startDaemonAndLoad()
            }
        }
        box.addView(title)
        box.addView(
            scroll,
            LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                0,
                1f
            )
        )
        box.addView(retry)
        root.addView(
            box,
            FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
        )
    }

    @SuppressLint("SetJavaScriptEnabled")
    private fun openWebView(url: String) {
        val root = rootLayout ?: return
        root.removeAllViews()
        val wv = WebView(this).apply {
            setBackgroundColor(Color.parseColor("#050811"))
            settings.javaScriptEnabled = true
            settings.domStorageEnabled = true
            settings.allowFileAccess = true
            settings.useWideViewPort = true
            settings.loadWithOverviewMode = true
            webViewClient = object : WebViewClient() {}
            webChromeClient = object : WebChromeClient() {
                override fun onShowFileChooser(
                    view: WebView?,
                    callback: ValueCallback<Array<Uri>>?,
                    params: FileChooserParams?
                ): Boolean {
                    fileCallback?.onReceiveValue(null)
                    fileCallback = callback
                    val intent = params?.createIntent() ?: Intent(Intent.ACTION_GET_CONTENT).apply {
                        addCategory(Intent.CATEGORY_OPENABLE)
                        type = "image/*"
                    }
                    return try {
                        @Suppress("DEPRECATION")
                        startActivityForResult(intent, fileChooserReq)
                        true
                    } catch (_: Throwable) {
                        fileCallback = null
                        false
                    }
                }
            }
        }
        webView = wv
        root.addView(
            wv,
            FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            )
        )
        wv.loadUrl(url)
    }

    @Deprecated("Deprecated in Java")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        @Suppress("DEPRECATION")
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode == fileChooserReq) {
            val res = WebChromeClient.FileChooserParams.parseResult(resultCode, data)
            fileCallback?.onReceiveValue(res)
            fileCallback = null
        }
    }

    @Deprecated("Deprecated in Java")
    override fun onBackPressed() {
        val wv = webView
        if (wv != null && wv.canGoBack()) {
            wv.goBack()
        } else {
            @Suppress("DEPRECATION")
            super.onBackPressed()
        }
    }

    override fun onDestroy() {
        destroyed = true
        fileCallback?.onReceiveValue(null)
        fileCallback = null
        webView?.visibility = View.GONE
        webView?.destroy()
        webView = null
        daemon?.destroy()
        daemon = null
        super.onDestroy()
    }
}
