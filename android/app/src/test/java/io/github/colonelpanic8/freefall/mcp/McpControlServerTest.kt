package io.github.colonelpanic8.freefall.mcp

import io.github.colonelpanic8.freefall.auth.SubscriptionAccess
import io.github.colonelpanic8.freefall.control.PortalCommand
import io.github.colonelpanic8.freefall.skydive.InputVisual
import io.github.colonelpanic8.freefall.skydive.SkydiveDisplay
import io.github.colonelpanic8.freefall.skydive.SkydiveInk
import io.github.colonelpanic8.freefall.skydive.SkydivePrompts
import io.github.colonelpanic8.freefall.skydive.SkydiveSession
import io.github.colonelpanic8.freefall.skydive.SkydiveSignaling
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.cancel
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.runBlocking
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.boolean
import kotlinx.serialization.json.int
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.net.Socket
import java.util.concurrent.Callable
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

class McpControlServerTest {
    private val http =
        OkHttpClient
            .Builder()
            .connectTimeout(5, TimeUnit.SECONDS)
            .readTimeout(15, TimeUnit.SECONDS)
            .build()

    private fun jsonBody(raw: String) = raw.toRequestBody("application/json".toMediaType())

    private fun parseJson(text: String): JsonObject = Json.parseToJsonElement(text).jsonObject

    private fun baseUrl(server: McpHttpServer) = "http://127.0.0.1:${server.boundPort}"

    @Test
    fun `status, routing, and bearer token authentication match Rust contract`() {
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
        try {
            val launcher = ScriptedLauncher { _, _ -> error("unused") }
            val coordinator = McpSessionCoordinator(scope, launcher)

            // LAN without token must refuse to bind.
            val unsafeLan =
                McpHttpServer(
                    bindAddress = McpHttpServer.LAN_ADDRESS,
                    requestedPort = 0,
                    tokenProvider = { null },
                    coordinator = coordinator,
                )
            assertTrue(runCatching { unsafeLan.start() }.exceptionOrNull() is IllegalStateException)

            // Loopback without token works out of the box (for adb forward).
            val loopback =
                McpHttpServer(
                    bindAddress = McpHttpServer.LOOPBACK_ADDRESS,
                    requestedPort = 0,
                    tokenProvider = { null },
                    coordinator = coordinator,
                )
            loopback.start()
            try {
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(loopback)}/status")
                            .get()
                            .build(),
                    ).execute()
                    .use { resp ->
                        assertEquals(200, resp.code)
                        val body = parseJson(resp.body.string())
                        assertEquals("0.27.1-test", body["version"]?.jsonPrimitive?.content)
                        assertEquals("idle", body["state"]?.jsonPrimitive?.content)
                        assertTrue(body["signed_in"]?.jsonPrimitive?.boolean == true)
                        assertTrue(body["screen_control_ready"]?.jsonPrimitive?.boolean == true)
                        assertEquals("shizuku", body["active_route"]?.jsonPrimitive?.content)
                        assertEquals("Test Phone", body["device"]?.jsonPrimitive?.content)
                        assertFalse(body["auth_required"]?.jsonPrimitive?.boolean == true)
                        assertEquals(JsonNull, body["active_session"])
                    }

                // Wrong method -> 405, unknown path -> 404
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(loopback)}/status")
                            .post(jsonBody("{}"))
                            .build(),
                    ).execute()
                    .use {
                        assertEquals(405, it.code)
                    }
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(loopback)}/run")
                            .get()
                            .build(),
                    ).execute()
                    .use {
                        assertEquals(405, it.code)
                    }
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(loopback)}/nope")
                            .get()
                            .build(),
                    ).execute()
                    .use {
                        assertEquals(404, it.code)
                    }
            } finally {
                loopback.close()
            }

            // Authenticated server enforces Bearer token.
            val authed =
                McpHttpServer(
                    bindAddress = McpHttpServer.LOOPBACK_ADDRESS,
                    requestedPort = 0,
                    tokenProvider = { "secret-token-123" },
                    coordinator = coordinator,
                )
            authed.start()
            try {
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(authed)}/status")
                            .get()
                            .build(),
                    ).execute()
                    .use {
                        assertEquals(401, it.code)
                    }
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(authed)}/status")
                            .header("Authorization", "Bearer wrong-token")
                            .get()
                            .build(),
                    ).execute()
                    .use {
                        assertEquals(401, it.code)
                    }
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(authed)}/status")
                            .header("Authorization", "Bearer secret-token-123")
                            .get()
                            .build(),
                    ).execute()
                    .use { resp ->
                        assertEquals(200, resp.code)
                        val body = parseJson(resp.body.string())
                        assertTrue(body["auth_required"]?.jsonPrimitive?.boolean == true)
                    }
            } finally {
                authed.close()
            }
        } finally {
            scope.cancel()
        }
    }

    @Test
    fun `inspect mode blocks input and shape drawing while capturing text1 reply without overlay`() {
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
        try {
            lateinit var fakeSession: FakeMcpSession
            val launcher =
                ScriptedLauncher { _, _ ->
                    fakeSession = FakeMcpSession(overlayAllowed = false)
                    fakeSession.batch(
                        ready("c1", """"type":"computer.click","x":100,"y":200"""),
                        ready("d1", """"type":"computer.ink","tool":"pen","points":["10,20","50,60"]"""),
                        ready("r1", """"type":"computer.ink","tool":"text1","text":"Battery is 85%","points":["40,90"]"""),
                        ready("s1", """"type":"computer.stop""""),
                    )
                    OpenedMcpSession(fakeSession)
                }
            val coordinator = McpSessionCoordinator(scope, launcher)
            val server = McpHttpServer(requestedPort = 0, coordinator = coordinator)
            server.start()
            try {
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(server)}/run")
                            .post(jsonBody("""{"goal":"Check battery","mode":"inspect"}"""))
                            .build(),
                    ).execute()
                    .use { resp ->
                        assertEquals(200, resp.code)
                        val body = parseJson(resp.body.string())
                        assertEquals("completed", body["status"]?.jsonPrimitive?.content)
                        assertEquals("inspect", body["mode"]?.jsonPrimitive?.content)
                        assertEquals("Battery is 85%", body["reply"]?.jsonPrimitive?.content)
                        assertNull(body["ink_kept_secs"])
                        assertTrue(fakeSession.inputs.isEmpty())
                        assertTrue(fakeSession.drawings.isEmpty())

                        val actions = body["actions"]?.jsonArray.orEmpty()
                        assertEquals(2, actions.size)
                        assertFalse(actions[0].jsonObject["succeeded"]?.jsonPrimitive?.boolean == true)
                        assertTrue(
                            actions[0]
                                .jsonObject["error"]
                                ?.jsonPrimitive
                                ?.content
                                .orEmpty()
                                .contains("inspect"),
                        )
                        assertFalse(actions[1].jsonObject["succeeded"]?.jsonPrimitive?.boolean == true)
                        assertTrue(
                            actions[1]
                                .jsonObject["error"]
                                ?.jsonPrimitive
                                ?.content
                                .orEmpty()
                                .contains("inspect"),
                        )
                        assertEquals(listOf("failed", "failed", "succeeded", "succeeded"), fakeSession.statuses())
                    }
            } finally {
                server.close()
            }
        } finally {
            scope.cancel()
        }
    }

    @Test
    fun `annotate mode blocks touch input, draws ink, retains overlay, and stop clears it`() {
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
        try {
            val clearedCount = AtomicInteger(0)
            lateinit var fakeSession: FakeMcpSession
            val launcher =
                ScriptedLauncher { _, _ ->
                    fakeSession = FakeMcpSession(overlayAllowed = true)
                    fakeSession.batch(
                        ready("tap", """"type":"computer.click","x":100,"y":200"""),
                        ready("pen", """"type":"computer.ink","tool":"pen2","points":["10,20","80,90"]"""),
                        ready("lbl", """"type":"computer.ink","tool":"text1","text":"Tap Wi-Fi here","points":["80,90"]"""),
                        ready("done", """"type":"computer.stop""""),
                    )
                    OpenedMcpSession(
                        session = fakeSession,
                        retainInk = {
                            object : RetainedOverlayHandle {
                                override fun clear() {
                                    clearedCount.incrementAndGet()
                                }
                            }
                        },
                    )
                }
            val coordinator = McpSessionCoordinator(scope, launcher)
            val server = McpHttpServer(requestedPort = 0, coordinator = coordinator)
            server.start()
            try {
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(server)}/run")
                            .post(jsonBody("""{"goal":"Point to Wi-Fi","mode":"annotate","keep_ink_secs":30}"""))
                            .build(),
                    ).execute()
                    .use { resp ->
                        assertEquals(200, resp.code)
                        val body = parseJson(resp.body.string())
                        assertEquals("completed", body["status"]?.jsonPrimitive?.content)
                        assertEquals("annotate", body["mode"]?.jsonPrimitive?.content)
                        assertEquals("Tap Wi-Fi here", body["reply"]?.jsonPrimitive?.content)
                        assertEquals(30, body["ink_kept_secs"]?.jsonPrimitive?.int)
                        assertTrue(fakeSession.inputs.isEmpty())
                        assertEquals(2, fakeSession.drawings.size)
                    }

                // Status should show retaining_ink.
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(server)}/status")
                            .get()
                            .build(),
                    ).execute()
                    .use { resp ->
                        val body = parseJson(resp.body.string())
                        assertEquals("retaining_ink", body["state"]?.jsonPrimitive?.content)
                        val rem = body["retained_ink_remaining_secs"]?.jsonPrimitive?.int ?: 0
                        assertTrue("remaining=$rem", rem in 1..30)
                    }

                // Stop clears retained overlay.
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(server)}/stop")
                            .post(jsonBody("{}"))
                            .build(),
                    ).execute()
                    .use { resp ->
                        assertEquals(200, resp.code)
                        val body = parseJson(resp.body.string())
                        assertEquals("stopped", body["status"]?.jsonPrimitive?.content)
                        assertTrue(body["cleared_overlay"]?.jsonPrimitive?.boolean == true)
                        assertEquals(1, clearedCount.get())
                    }

                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(server)}/status")
                            .get()
                            .build(),
                    ).execute()
                    .use { resp ->
                        val body = parseJson(resp.body.string())
                        assertEquals("idle", body["state"]?.jsonPrimitive?.content)
                        assertEquals(JsonNull, body["retained_ink_remaining_secs"])
                    }
            } finally {
                server.close()
            }
        } finally {
            scope.cancel()
        }
    }

    @Test
    fun `operate mode confirmation supports approve, deny, and mismatched session rejection`() {
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
        try {
            // Case 1: allow = true
            lateinit var sessionApprove: FakeMcpSession
            val launcherApprove =
                ScriptedLauncher { _, _ ->
                    sessionApprove = FakeMcpSession(overlayAllowed = true)
                    sessionApprove.batch(
                        ready("cfm1", """"type":"computer.confirm","title":"Send payment?","detail":"Tap Pay button""""),
                    )
                    sessionApprove.onReceipt = {
                        if (sessionApprove.sent.size == 1) {
                            sessionApprove.batch(
                                ready("tap1", """"type":"computer.click","x":200,"y":400"""),
                                ready("rep1", """"type":"computer.ink","tool":"text1","text":"Paid","points":["40,90"]"""),
                                ready("stop1", """"type":"computer.stop""""),
                            )
                        }
                    }
                    OpenedMcpSession(sessionApprove)
                }
            val serverApprove = McpHttpServer(requestedPort = 0, coordinator = McpSessionCoordinator(scope, launcherApprove))
            serverApprove.start()
            try {
                val sessionId: String
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(serverApprove)}/run")
                            .post(jsonBody("""{"goal":"Send payment","mode":"operate","auto_confirm":false}"""))
                            .build(),
                    ).execute()
                    .use { resp ->
                        assertEquals(200, resp.code)
                        val body = parseJson(resp.body.string())
                        assertEquals("needs_confirmation", body["status"]?.jsonPrimitive?.content)
                        sessionId = body["session_id"]!!.jsonPrimitive.content
                        val pending = body["pending_confirmation"]!!.jsonObject
                        assertEquals("cfm1", pending["command_id"]?.jsonPrimitive?.content)
                        assertEquals("Send payment?", pending["title"]?.jsonPrimitive?.content)
                        assertEquals("Tap Pay button", pending["detail"]?.jsonPrimitive?.content)
                    }

                // Concurrent /run while waiting for confirmation -> 409 Conflict
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(serverApprove)}/run")
                            .post(jsonBody("""{"goal":"Another task","mode":"inspect"}"""))
                            .build(),
                    ).execute()
                    .use { assertEquals(409, it.code) }

                // Mismatched session_id on /confirm -> 409 Conflict
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(serverApprove)}/confirm")
                            .post(jsonBody("""{"session_id":"wrong_id","allow":true}"""))
                            .build(),
                    ).execute()
                    .use { assertEquals(409, it.code) }

                // Status reports needs_confirmation
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(serverApprove)}/status")
                            .get()
                            .build(),
                    ).execute()
                    .use { resp ->
                        val body = parseJson(resp.body.string())
                        assertEquals("needs_confirmation", body["state"]?.jsonPrimitive?.content)
                        assertEquals(
                            sessionId,
                            body["active_session"]
                                ?.jsonObject
                                ?.get("session_id")
                                ?.jsonPrimitive
                                ?.content,
                        )
                    }

                // Approve confirmation -> resumes and completes
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(serverApprove)}/confirm")
                            .post(jsonBody("""{"session_id":"$sessionId","allow":true}"""))
                            .build(),
                    ).execute()
                    .use { resp ->
                        assertEquals(200, resp.code)
                        val body = parseJson(resp.body.string())
                        assertEquals("completed", body["status"]?.jsonPrimitive?.content)
                        assertEquals(sessionId, body["session_id"]?.jsonPrimitive?.content)
                        assertEquals("Paid", body["reply"]?.jsonPrimitive?.content)
                        assertEquals(1, sessionApprove.inputs.size)
                        val actions = body["actions"]!!.jsonArray
                        assertTrue(actions.any { it.jsonObject["command_type"]?.jsonPrimitive?.content == "computer.click" })
                    }
            } finally {
                serverApprove.close()
            }

            // Case 2: allow = false
            lateinit var sessionDeny: FakeMcpSession
            val launcherDeny =
                ScriptedLauncher { _, _ ->
                    sessionDeny = FakeMcpSession(overlayAllowed = true)
                    sessionDeny.batch(
                        ready("cfm2", """"type":"computer.confirm","title":"Delete account?""""),
                    )
                    sessionDeny.onReceipt = {
                        if (sessionDeny.sent.size == 1) {
                            sessionDeny.batch(
                                ready("rep2", """"type":"computer.ink","tool":"text1","text":"Cancelled by user","points":["40,90"]"""),
                                ready("stop2", """"type":"computer.stop""""),
                            )
                        }
                    }
                    OpenedMcpSession(sessionDeny)
                }
            val serverDeny = McpHttpServer(requestedPort = 0, coordinator = McpSessionCoordinator(scope, launcherDeny))
            serverDeny.start()
            try {
                val sid =
                    http
                        .newCall(
                            Request
                                .Builder()
                                .url("${baseUrl(serverDeny)}/run")
                                .post(jsonBody("""{"goal":"Delete account","mode":"operate","auto_confirm":false}"""))
                                .build(),
                        ).execute()
                        .use { resp ->
                            val body = parseJson(resp.body.string())
                            assertEquals("needs_confirmation", body["status"]?.jsonPrimitive?.content)
                            body["session_id"]!!.jsonPrimitive.content
                        }

                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(serverDeny)}/confirm")
                            .post(jsonBody("""{"session_id":"$sid","allow":false}"""))
                            .build(),
                    ).execute()
                    .use { resp ->
                        assertEquals(200, resp.code)
                        val body = parseJson(resp.body.string())
                        assertEquals("completed", body["status"]?.jsonPrimitive?.content)
                        assertEquals("Cancelled by user", body["reply"]?.jsonPrimitive?.content)
                        assertTrue(sessionDeny.inputs.isEmpty())
                        val firstReceipt =
                            sessionDeny.sent
                                .first()["results"]!!
                                .jsonArray
                                .first()
                                .jsonObject
                        assertEquals("failed", firstReceipt["status"]?.jsonPrimitive?.content)
                        assertEquals("confirmation_denied", firstReceipt["code"]?.jsonPrimitive?.content)
                    }
            } finally {
                serverDeny.close()
            }
        } finally {
            scope.cancel()
        }
    }

    @Test
    fun `concurrent run returns 409 and stop kill switch cancels an active run`() {
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
        val pool = Executors.newFixedThreadPool(2)
        try {
            val connected = CompletableDeferred<Unit>()
            val launcher =
                ScriptedLauncher { _, _ ->
                    val s = FakeMcpSession(overlayAllowed = true, onConnected = { connected.complete(Unit) })
                    OpenedMcpSession(s)
                }
            val server = McpHttpServer(requestedPort = 0, coordinator = McpSessionCoordinator(scope, launcher))
            server.start()
            try {
                val firstRun =
                    pool.submit(
                        Callable {
                            http
                                .newCall(
                                    Request
                                        .Builder()
                                        .url("${baseUrl(server)}/run")
                                        .post(jsonBody("""{"goal":"Long running task","mode":"inspect","timeout_secs":30}"""))
                                        .build(),
                                ).execute()
                                .use { it.code to parseJson(it.body.string()) }
                        },
                    )
                runBlocking { connected.await() }

                // Second concurrent /run must get 409 Conflict.
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(server)}/run")
                            .post(jsonBody("""{"goal":"Competing task","mode":"inspect"}"""))
                            .build(),
                    ).execute()
                    .use { resp ->
                        assertEquals(409, resp.code)
                    }

                // Kill switch /stop terminates the running session.
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(server)}/stop")
                            .post(jsonBody("{}"))
                            .build(),
                    ).execute()
                    .use { resp ->
                        assertEquals(200, resp.code)
                        val body = parseJson(resp.body.string())
                        assertEquals("stopped", body["status"]?.jsonPrimitive?.content)
                        assertNotNull(body["stopped_session_id"]?.jsonPrimitive?.content)
                    }

                val (code, runBody) = firstRun.get(10, TimeUnit.SECONDS)
                assertEquals(200, code)
                assertEquals("stopped", runBody["status"]?.jsonPrimitive?.content)
            } finally {
                server.close()
            }
        } finally {
            pool.shutdownNow()
            scope.cancel()
        }
    }

    @Test
    fun `malformed requests never crash the server`() {
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
        try {
            val launcher = ScriptedLauncher { _, _ -> error("unused") }
            val server = McpHttpServer(requestedPort = 0, coordinator = McpSessionCoordinator(scope, launcher))
            server.start()
            try {
                // Raw malformed HTTP line
                Socket("127.0.0.1", server.boundPort).use { sock ->
                    sock.soTimeout = 3000
                    sock.getOutputStream().write("GARBAGE\r\n\r\n".toByteArray())
                    sock.getOutputStream().flush()
                    val reply = sock.getInputStream().bufferedReader().readLine()
                    assertTrue("got=$reply", reply.orEmpty().contains("400"))
                }

                // Oversized Content-Length -> 413
                Socket("127.0.0.1", server.boundPort).use { sock ->
                    sock.soTimeout = 3000
                    val req = "POST /run HTTP/1.1\r\nHost: localhost\r\nContent-Length: 9999999\r\n\r\n"
                    sock.getOutputStream().write(req.toByteArray())
                    sock.getOutputStream().flush()
                    val reply = sock.getInputStream().bufferedReader().readLine()
                    assertTrue("got=$reply", reply.orEmpty().contains("413"))
                }

                // Invalid JSON and invalid parameters -> 400
                for (badBody in listOf(
                    "",
                    "{not json",
                    "[]",
                    """{"goal":""}""",
                    """{"goal":"ok","mode":"destroy"}""",
                    """{"goal":"ok","timeout_secs":1}""",
                    """{"goal":"ok","timeout_secs":999}""",
                    """{"goal":"ok","keep_ink_secs":-5}""",
                    """{"goal":"ok","auto_confirm":"yes"}""",
                )) {
                    http
                        .newCall(
                            Request
                                .Builder()
                                .url("${baseUrl(server)}/run")
                                .post(jsonBody(badBody))
                                .build(),
                        ).execute()
                        .use { resp ->
                            assertEquals("body=$badBody", 400, resp.code)
                        }
                }

                // Server must still serve /status cleanly after all malformed inputs.
                http
                    .newCall(
                        Request
                            .Builder()
                            .url("${baseUrl(server)}/status")
                            .get()
                            .build(),
                    ).execute()
                    .use { resp ->
                        assertEquals(200, resp.code)
                        assertEquals("idle", parseJson(resp.body.string())["state"]?.jsonPrimitive?.content)
                    }
            } finally {
                server.close()
            }
        } finally {
            scope.cancel()
        }
    }

    @Test
    fun `signaling embeds mode-specific MCP instructions`() {
        val access = SubscriptionAccess { error("No network") }
        val display = SkydiveDisplay(640, 1152, 1080, 1920)
        for ((mode, expected) in listOf(
            McpRunMode.INSPECT to SkydivePrompts.MCP_INSPECT,
            McpRunMode.ANNOTATE to SkydivePrompts.MCP_ANNOTATE,
            McpRunMode.OPERATE to SkydivePrompts.MCP_OPERATE,
        )) {
            val payload = SkydiveSignaling(access, "low", mcpMode = mode).payload("offer", "goal", display)
            val context = payload["session"]!!.jsonObject["context"]!!.jsonPrimitive.content
            assertTrue(mode.wireName, context.contains(expected))
        }
    }

    private fun ready(
        id: String,
        body: String,
    ): String = """{"op":"ready","command_id":"$id","command":{$body},"input_video_capture_ntp_ms":2208988801000}"""

    private class ScriptedLauncher(
        private val opener: suspend (McpRunRequest, McpExecutionPolicy) -> OpenedMcpSession,
    ) : McpSessionLauncher {
        var externalBusy = AtomicBoolean(false)

        override fun isBusyExternally(): Boolean = externalBusy.get()

        override fun statusInfo(): McpHostInfo =
            McpHostInfo(
                version = "0.27.1-test",
                signedIn = true,
                screenControlReady = true,
                activeRoute = "shizuku",
                overlayGranted = true,
                device = "Test Phone",
                androidSdk = 35,
            )

        override suspend fun openSession(
            request: McpRunRequest,
            policy: McpExecutionPolicy,
        ): OpenedMcpSession = opener(request, policy)
    }

    private class FakeMcpSession(
        private val overlayAllowed: Boolean,
        private val onConnected: () -> Unit = {},
    ) : SkydiveSession {
        override val backend: String = "shizuku"
        override val display = SkydiveDisplay(640, 1152, 1080, 1920)
        override val events = Channel<String>(Channel.UNLIMITED)
        override val visibleSinceMillis: Long = 500L
        override val overlayProblem: String? get() = if (overlayAllowed) null else "overlay is disabled for this session"

        val inputs = mutableListOf<PortalCommand>()
        val drawings = mutableListOf<SkydiveInk>()
        val sent = mutableListOf<JsonObject>()
        var onReceipt: (() -> Unit)? = null

        fun batch(vararg updates: String) {
            events.trySend("""{"type":"computer.commands","updates":[${updates.joinToString(",")}]}""")
        }

        fun statuses(): List<String> =
            sent
                .filter { it["type"]?.jsonPrimitive?.content == "computer.command.results" }
                .flatMap { it["results"]!!.jsonArray }
                .map { it.jsonObject["status"]!!.jsonPrimitive.content }

        override fun captureMillis(ntpMillis: Long): Long = (ntpMillis - 2_208_988_800_000L).coerceAtLeast(0L)

        override suspend fun draw(ink: SkydiveInk): String? {
            if (!overlayAllowed) return overlayProblem
            drawings += ink
            return null
        }

        override suspend fun showInput(visual: InputVisual) = Unit

        override suspend fun connect(goal: String): SkydiveDisplay {
            onConnected()
            return display
        }

        override fun interrupt() = Unit

        override suspend fun reconnect(): SkydiveDisplay = display

        override suspend fun stream() = awaitCancellation()

        override fun send(event: String): Boolean {
            sent += Json.parseToJsonElement(event).jsonObject
            onReceipt?.invoke()
            return true
        }

        override fun moveCursor(
            x: Int,
            y: Int,
        ) = Unit

        override suspend fun perform(
            command: PortalCommand,
            current: () -> Boolean,
        ): Boolean {
            inputs += command
            return true
        }

        override suspend fun close() {
            events.close()
        }
    }
}
