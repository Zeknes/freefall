package io.github.colonelpanic8.freefall.auth

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Deferred
import java.io.BufferedInputStream
import java.io.ByteArrayOutputStream
import java.io.Closeable
import java.io.IOException
import java.io.InputStream
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.SocketException
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Loopback HTTP server on `127.0.0.1:1455` receiving the OpenAI OAuth `/auth/callback` redirect.
 */
class ChatGptCallbackServer private constructor(
    private val serverSocket: ServerSocket,
    private val expectedState: String,
    private val completer: CompletableDeferred<ChatGptCallbackResult>,
) : Closeable {
    private val closed = AtomicBoolean(false)

    val boundPort: Int get() = serverSocket.localPort

    val result: Deferred<ChatGptCallbackResult> get() = completer

    private fun startLoop() {
        Thread(::acceptLoop, "freefall-oauth-callback").apply {
            isDaemon = true
            start()
        }
    }

    private fun acceptLoop() {
        while (!closed.get() && !serverSocket.isClosed) {
            val client =
                try {
                    serverSocket.accept()
                } catch (_: SocketException) {
                    break
                } catch (_: IOException) {
                    break
                }
            val done = handleClient(client)
            if (done) {
                close()
                return
            }
        }
    }

    private fun handleClient(client: Socket): Boolean {
        client.use { socket ->
            socket.soTimeout = CLIENT_TIMEOUT_MS
            val requestLine =
                try {
                    val input = BufferedInputStream(socket.getInputStream())
                    val line = readLine(input) ?: return false
                    // Drain headers so the browser receives a clean HTTP response.
                    while (true) {
                        val header = readLine(input) ?: break
                        if (header.isEmpty()) break
                    }
                    line
                } catch (_: Exception) {
                    return false
                }

            val parts = requestLine.split(' ')
            if (parts.size < 2) {
                writeText(socket, 400, "Bad Request", "Bad Request")
                return false
            }
            val method = parts[0].uppercase()
            val target = parts[1]
            val qIndex = target.indexOf('?')
            val path = if (qIndex >= 0) target.substring(0, qIndex) else target
            val query = if (qIndex >= 0) target.substring(qIndex + 1) else ""

            if (path == "/favicon.ico") {
                writeEmpty(socket, 204, "No Content")
                return false
            }
            if (method != "GET" || path != ChatGpt.CALLBACK_PATH) {
                writeText(socket, 404, "Not Found", "Not Found")
                return false
            }

            return try {
                val parsed = parseCallbackQuery(query, expectedState = expectedState)
                writeHtml(
                    socket = socket,
                    statusCode = 200,
                    statusText = "OK",
                    title = "Sign-in complete",
                    heading = "ChatGPT authorization complete",
                    body = "You can close this tab and return to Freefall.",
                )
                completer.complete(parsed)
                true
            } catch (error: ChatGptAuthException) {
                writeHtml(
                    socket = socket,
                    statusCode = 400,
                    statusText = "Bad Request",
                    title = "Sign-in incomplete",
                    heading = "Authorization failed",
                    body = error.message,
                )
                if (error.code == "oauth_error") {
                    completer.completeExceptionally(error)
                    true
                } else {
                    false
                }
            }
        }
    }

    override fun close() {
        if (!closed.compareAndSet(false, true)) return
        runCatching { serverSocket.close() }
        if (!completer.isCompleted) {
            completer.completeExceptionally(ChatGptAuthException("cancelled", "Local sign-in listener closed."))
        }
    }

    private fun readLine(input: InputStream): String? {
        val out = ByteArrayOutputStream()
        var sawAny = false
        while (true) {
            val b = input.read()
            if (b < 0) return if (!sawAny) null else out.toString(Charsets.ISO_8859_1.name()).trimEnd('\r')
            sawAny = true
            if (b == '\n'.code) return out.toString(Charsets.ISO_8859_1.name()).trimEnd('\r')
            if (out.size() >= MAX_LINE_BYTES) return null
            out.write(b)
        }
    }

    private fun writeEmpty(
        socket: Socket,
        statusCode: Int,
        statusText: String,
    ) {
        val header =
            "HTTP/1.1 $statusCode $statusText\r\n" +
                "Content-Length: 0\r\n" +
                "Connection: close\r\n\r\n"
        runCatching {
            val out = socket.getOutputStream()
            out.write(header.toByteArray(Charsets.US_ASCII))
            out.flush()
        }
    }

    private fun writeText(
        socket: Socket,
        statusCode: Int,
        statusText: String,
        body: String,
    ) {
        val bytes = body.toByteArray(Charsets.UTF_8)
        val header =
            "HTTP/1.1 $statusCode $statusText\r\n" +
                "Content-Type: text/plain; charset=utf-8\r\n" +
                "Content-Length: ${bytes.size}\r\n" +
                "Connection: close\r\n\r\n"
        runCatching {
            val out = socket.getOutputStream()
            out.write(header.toByteArray(Charsets.US_ASCII))
            out.write(bytes)
            out.flush()
        }
    }

    private fun writeHtml(
        socket: Socket,
        statusCode: Int,
        statusText: String,
        title: String,
        heading: String,
        body: String,
    ) {
        val html =
            "<!doctype html><html><head><meta charset=\"utf-8\">" +
                "<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">" +
                "<title>${escapeHtml(title)}</title>" +
                "<style>body{font-family:system-ui,-apple-system,sans-serif;max-width:440px;" +
                "margin:14vh auto;padding:0 20px;line-height:1.6;color:#1f2328}" +
                "h1{font-size:20px;margin-bottom:8px}p{color:#57606a}</style></head>" +
                "<body><h1>${escapeHtml(heading)}</h1><p>${escapeHtml(body)}</p></body></html>"
        val bytes = html.toByteArray(Charsets.UTF_8)
        val header =
            "HTTP/1.1 $statusCode $statusText\r\n" +
                "Content-Type: text/html; charset=utf-8\r\n" +
                "Content-Length: ${bytes.size}\r\n" +
                "Cache-Control: no-store\r\n" +
                "Connection: close\r\n\r\n"
        runCatching {
            val out = socket.getOutputStream()
            out.write(header.toByteArray(Charsets.US_ASCII))
            out.write(bytes)
            out.flush()
        }
    }

    private fun escapeHtml(raw: String): String =
        buildString(raw.length) {
            for (ch in raw) {
                when (ch) {
                    '&' -> append("&amp;")
                    '<' -> append("&lt;")
                    '>' -> append("&gt;")
                    '"' -> append("&quot;")
                    '\'' -> append("&#39;")
                    else -> append(ch)
                }
            }
        }

    companion object {
        private const val CLIENT_TIMEOUT_MS = 10_000
        private const val MAX_LINE_BYTES = 16 * 1024

        fun start(
            expectedState: String,
            port: Int = ChatGpt.CALLBACK_PORT,
        ): ChatGptCallbackServer {
            val socket =
                ServerSocket().apply {
                    reuseAddress = true
                    bind(java.net.InetSocketAddress(InetAddress.getByName("127.0.0.1"), port), 8)
                }
            val instance = ChatGptCallbackServer(socket, expectedState, CompletableDeferred())
            instance.startLoop()
            return instance
        }
    }
}
