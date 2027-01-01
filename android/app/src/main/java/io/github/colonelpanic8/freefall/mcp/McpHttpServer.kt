package io.github.colonelpanic8.freefall.mcp

import io.github.colonelpanic8.freefall.data.LogLevel
import kotlinx.coroutines.runBlocking
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.put
import java.io.BufferedInputStream
import java.io.ByteArrayOutputStream
import java.io.Closeable
import java.io.EOFException
import java.io.IOException
import java.io.InputStream
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.SocketException
import java.net.SocketTimeoutException
import java.security.MessageDigest
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

class McpHttpServer(
    val bindAddress: String = LOOPBACK_ADDRESS,
    private val requestedPort: Int = DEFAULT_MCP_PORT,
    private val tokenProvider: () -> String? = { null },
    private val coordinator: McpSessionCoordinator,
    private val log: (LogLevel, String) -> Unit = { _, _ -> },
) : Closeable {
    private val running = AtomicBoolean(false)
    private var serverSocket: ServerSocket? = null
    private var acceptThread: Thread? = null
    private var workers: ExecutorService? = null

    val isLoopbackOnly: Boolean get() = bindAddress == LOOPBACK_ADDRESS

    val boundPort: Int get() = serverSocket?.localPort ?: requestedPort

    val authRequired: Boolean
        get() = !isLoopbackOnly || !tokenProvider()?.trim().isNullOrEmpty()

    fun start() {
        check(running.compareAndSet(false, true)) { "MCP HTTP server is already running" }
        val configuredToken = tokenProvider()?.trim().orEmpty()
        if (!isLoopbackOnly && configuredToken.isEmpty()) {
            running.set(false)
            throw IllegalStateException("A Bearer token is required when listening on $bindAddress")
        }
        val socket =
            try {
                ServerSocket(requestedPort, 16, InetAddress.getByName(bindAddress)).apply {
                    reuseAddress = true
                }
            } catch (error: Exception) {
                running.set(false)
                throw error
            }
        serverSocket = socket
        val pool =
            Executors.newCachedThreadPool { task ->
                Thread(task, "freefall-mcp-http").apply { isDaemon = true }
            }
        workers = pool
        val thread =
            Thread({ acceptLoop(socket, pool) }, "freefall-mcp-accept").apply {
                isDaemon = true
                start()
            }
        acceptThread = thread
        log(LogLevel.INFO, "MCP control server listening on $bindAddress:${socket.localPort} (authRequired=$authRequired)")
    }

    override fun close() {
        if (!running.compareAndSet(true, false)) return
        runCatching { serverSocket?.close() }
        serverSocket = null
        workers?.shutdownNow()
        workers = null
        acceptThread = null
        log(LogLevel.INFO, "MCP control server stopped")
    }

    private fun acceptLoop(
        socket: ServerSocket,
        pool: ExecutorService,
    ) {
        while (running.get() && !socket.isClosed) {
            val client =
                try {
                    socket.accept()
                } catch (_: SocketException) {
                    break
                } catch (error: IOException) {
                    if (running.get()) {
                        log(LogLevel.WARNING, "MCP accept error: ${error.message ?: error.javaClass.simpleName}")
                    }
                    break
                }
            try {
                pool.execute { handleConnection(client) }
            } catch (_: Exception) {
                runCatching { client.close() }
            }
        }
    }

    private fun handleConnection(client: Socket) {
        client.use { socket ->
            socket.soTimeout = HEADER_READ_TIMEOUT_MS
            val response =
                try {
                    val request = readHttpRequest(BufferedInputStream(socket.getInputStream()))
                    if (request == null) {
                        return
                    }
                    if (request.parseError != null) {
                        HttpResponse(request.parseErrorStatus, errorJson(request.parseError))
                    } else if (!isAuthorized(request.headers["authorization"])) {
                        HttpResponse(401, errorJson("Unauthorized"))
                    } else {
                        socket.soTimeout = 0
                        route(request)
                    }
                } catch (_: SocketTimeoutException) {
                    HttpResponse(408, errorJson("Request timed out"))
                } catch (_: PayloadTooLargeException) {
                    HttpResponse(413, errorJson("Request body exceeds maximum size of $MAX_MCP_REQUEST_BODY_BYTES bytes"))
                } catch (error: MalformedHttpException) {
                    HttpResponse(400, errorJson(error.message ?: "Malformed HTTP request"))
                } catch (error: Exception) {
                    log(LogLevel.WARNING, "MCP HTTP handler error: ${error.javaClass.simpleName}")
                    HttpResponse(500, errorJson("Internal server error"))
                }
            runCatching { writeHttpResponse(socket, response) }
        }
    }

    private fun isAuthorized(authHeader: String?): Boolean {
        val expected = tokenProvider()?.trim().orEmpty()
        if (!isLoopbackOnly && expected.isEmpty()) {
            return false
        }
        if (expected.isEmpty()) {
            return true
        }
        val header = authHeader?.trim() ?: return false
        val prefix = "Bearer "
        if (header.length <= prefix.length || !header.startsWith(prefix, ignoreCase = true)) {
            return false
        }
        val provided = header.substring(prefix.length).trim()
        return MessageDigest.isEqual(
            expected.toByteArray(Charsets.UTF_8),
            provided.toByteArray(Charsets.UTF_8),
        )
    }

    private fun route(request: HttpRequest): HttpResponse {
        val path = request.path
        return when (path) {
            "/status" -> {
                if (request.method != "GET") {
                    HttpResponse(405, errorJson("Method not allowed; expected GET"))
                } else {
                    val snapshot = coordinator.status(bindAddress, boundPort, authRequired)
                    HttpResponse(200, snapshot.toJson().toString())
                }
            }

            "/run" -> {
                if (request.method != "POST") {
                    HttpResponse(405, errorJson("Method not allowed; expected POST"))
                } else {
                    handleJsonPost(request.body) { body ->
                        val parsed = parseMcpRunRequest(body)
                        runBlocking { coordinator.run(parsed) }.toJson().toString()
                    }
                }
            }

            "/confirm" -> {
                if (request.method != "POST") {
                    HttpResponse(405, errorJson("Method not allowed; expected POST"))
                } else {
                    handleJsonPost(request.body) { body ->
                        val parsed = parseMcpConfirmRequest(body)
                        runBlocking { coordinator.confirm(parsed) }.toJson().toString()
                    }
                }
            }

            "/stop" -> {
                if (request.method != "POST") {
                    HttpResponse(405, errorJson("Method not allowed; expected POST"))
                } else {
                    if (request.body.isNotEmpty()) {
                        val trimmed = request.body.toString(Charsets.UTF_8).trim()
                        if (trimmed.isNotEmpty()) {
                            val parsed = runCatching { Json.parseToJsonElement(trimmed) }.getOrNull()
                            if (parsed !is JsonObject) {
                                return HttpResponse(400, errorJson("Request body must be a JSON object"))
                            }
                        }
                    }
                    val result = runBlocking { coordinator.stop() }
                    HttpResponse(200, result.toJson().toString())
                }
            }

            else -> {
                HttpResponse(404, errorJson("Unknown endpoint '$path'"))
            }
        }
    }

    private fun handleJsonPost(
        rawBody: ByteArray,
        handler: (JsonObject) -> String,
    ): HttpResponse {
        val text = rawBody.toString(Charsets.UTF_8).trim()
        if (text.isEmpty()) {
            return HttpResponse(400, errorJson("Missing JSON request body"))
        }
        val element =
            try {
                Json.parseToJsonElement(text)
            } catch (_: Exception) {
                return HttpResponse(400, errorJson("Invalid JSON request body"))
            }
        if (element !is JsonObject) {
            return HttpResponse(400, errorJson("Request body must be a JSON object"))
        }
        return try {
            HttpResponse(200, handler(element))
        } catch (error: McpBadRequestException) {
            HttpResponse(400, errorJson(error.message ?: "Bad request"))
        } catch (error: McpConflictException) {
            HttpResponse(409, errorJson(error.message ?: "Conflict"))
        }
    }

    private data class HttpRequest(
        val method: String,
        val path: String,
        val headers: Map<String, String>,
        val body: ByteArray,
        val parseError: String? = null,
        val parseErrorStatus: Int = 400,
    )

    private data class HttpResponse(
        val status: Int,
        val bodyJson: String,
    )

    private class MalformedHttpException(
        message: String,
    ) : IllegalArgumentException(message)

    private class PayloadTooLargeException : IllegalArgumentException()

    private fun readHttpRequest(input: InputStream): HttpRequest? {
        val requestLine = readLine(input, MAX_HEADER_LINE_BYTES) ?: return null
        if (requestLine.isEmpty()) return null
        val parts = requestLine.split(' ')
        if (parts.size != 3 || !parts[2].startsWith("HTTP/")) {
            throw MalformedHttpException("Malformed HTTP request line")
        }
        val method = parts[0].uppercase()
        val rawTarget = parts[1]
        if (!rawTarget.startsWith("/")) {
            throw MalformedHttpException("Request target must start with '/'")
        }
        val path = rawTarget.substringBefore('?')

        val headers = LinkedHashMap<String, String>()
        var headerCount = 0
        while (true) {
            val line = readLine(input, MAX_HEADER_LINE_BYTES) ?: throw MalformedHttpException("Unexpected EOF in headers")
            if (line.isEmpty()) break
            if (++headerCount > MAX_HEADER_COUNT) {
                throw MalformedHttpException("Too many HTTP headers")
            }
            val colon = line.indexOf(':')
            if (colon <= 0) {
                throw MalformedHttpException("Malformed HTTP header")
            }
            val name = line.substring(0, colon).trim().lowercase()
            val value = line.substring(colon + 1).trim()
            headers[name] = value
        }

        if (headers["transfer-encoding"]?.contains("chunked", ignoreCase = true) == true) {
            return HttpRequest(method, path, headers, ByteArray(0), "Chunked transfer encoding is not supported", 400)
        }

        val contentLengthHeader = headers["content-length"]
        val contentLength =
            if (contentLengthHeader == null) {
                0
            } else {
                val parsed =
                    contentLengthHeader.toIntOrNull()
                        ?: throw MalformedHttpException("Invalid Content-Length header")
                if (parsed < 0) throw MalformedHttpException("Negative Content-Length header")
                if (parsed > MAX_MCP_REQUEST_BODY_BYTES) throw PayloadTooLargeException()
                parsed
            }

        val body =
            if (contentLength == 0) {
                ByteArray(0)
            } else {
                val buf = ByteArray(contentLength)
                var offset = 0
                while (offset < contentLength) {
                    val read = input.read(buf, offset, contentLength - offset)
                    if (read < 0) throw EOFException("Truncated request body")
                    offset += read
                }
                buf
            }
        return HttpRequest(method, path, headers, body)
    }

    private fun readLine(
        input: InputStream,
        maxBytes: Int,
    ): String? {
        val out = ByteArrayOutputStream()
        var sawAny = false
        while (true) {
            val b = input.read()
            if (b < 0) {
                return if (!sawAny) null else out.toString(Charsets.ISO_8859_1.name()).trimEnd('\r')
            }
            sawAny = true
            if (b == '\n'.code) {
                return out.toString(Charsets.ISO_8859_1.name()).trimEnd('\r')
            }
            if (out.size() >= maxBytes) {
                throw MalformedHttpException("HTTP header line too long")
            }
            out.write(b)
        }
    }

    private fun writeHttpResponse(
        socket: Socket,
        response: HttpResponse,
    ) {
        val bodyBytes = response.bodyJson.toByteArray(Charsets.UTF_8)
        val reason =
            when (response.status) {
                200 -> "OK"
                400 -> "Bad Request"
                401 -> "Unauthorized"
                404 -> "Not Found"
                405 -> "Method Not Allowed"
                408 -> "Request Timeout"
                409 -> "Conflict"
                413 -> "Payload Too Large"
                else -> "Internal Server Error"
            }
        val header =
            buildString {
                append("HTTP/1.1 ")
                append(response.status)
                append(' ')
                append(reason)
                append("\r\n")
                append("Content-Type: application/json; charset=utf-8\r\n")
                append("Content-Length: ")
                append(bodyBytes.size)
                append("\r\n")
                append("Cache-Control: no-store\r\n")
                append("Connection: close\r\n\r\n")
            }
        val out = socket.getOutputStream()
        out.write(header.toByteArray(Charsets.US_ASCII))
        out.write(bodyBytes)
        out.flush()
    }

    private fun errorJson(message: String): String =
        buildJsonObject {
            put("error", message)
        }.toString()

    companion object {
        const val LOOPBACK_ADDRESS = "127.0.0.1"
        const val LAN_ADDRESS = "0.0.0.0"
        private const val HEADER_READ_TIMEOUT_MS = 10_000
        private const val MAX_HEADER_LINE_BYTES = 8 * 1024
        private const val MAX_HEADER_COUNT = 64
    }
}
