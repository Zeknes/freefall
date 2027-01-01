package io.github.colonelpanic8.freefall.auth

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.async
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestCoroutineScheduler
import kotlinx.coroutines.test.runTest
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Protocol
import okhttp3.Request
import okhttp3.Response
import okhttp3.ResponseBody.Companion.toResponseBody
import okio.Buffer
import okio.ByteString.Companion.encodeUtf8
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.IOException
import java.net.SocketTimeoutException
import java.util.Random

class ChatGptLoginTest {
    private val claims =
        """
        {"email":"freefall@example.test","exp":2000000000,
        "https://api.openai.com/auth":{"chatgpt_account_id":"acct-1","chatgpt_plan_type":"pro"}}
        """.trimIndent()
    private val token = "aGVhZGVy.${claims.encodeUtf8().base64Url()}.c2ln"
    private val sent = mutableMapOf<String, String>()
    private var pendingPolls = 2
    private var unreachablePolls = 0
    private var tokenPolls = 0

    private fun client(vararg overrides: Pair<String, Pair<Int, String>>) =
        OkHttpClient
            .Builder()
            .addInterceptor { chain ->
                val path = chain.request().url.encodedPath
                val buffer = Buffer().also { chain.request().body?.writeTo(it) }
                sent[path] = buffer.readUtf8()
                if (path == "/api/accounts/deviceauth/token") {
                    tokenPolls++
                    if (unreachablePolls > 0) {
                        unreachablePolls--
                        throw SocketTimeoutException("timeout")
                    }
                }
                val override = overrides.toMap()[path]
                val (code, body) =
                    override ?: when (path) {
                        "/api/accounts/deviceauth/usercode" -> {
                            200 to """{"device_auth_id":"dev-1","user_code":"BB4Z-SVECM","interval":"1"}"""
                        }

                        "/api/accounts/deviceauth/token" -> {
                            if (pendingPolls-- > 0) {
                                403 to """{"detail":"pending"}"""
                            } else {
                                200 to """{"authorization_code":"code-1","code_challenge":"chal","code_verifier":"ver"}"""
                            }
                        }

                        "/oauth/token" -> {
                            200 to """{"id_token":"$token","access_token":"$token","refresh_token":"refresh-2"}"""
                        }

                        else -> {
                            404 to "{}"
                        }
                    }
                Response
                    .Builder()
                    .request(chain.request())
                    .protocol(Protocol.HTTP_1_1)
                    .code(code)
                    .message("x")
                    .body(body.toResponseBody("application/json".toMediaType()))
                    .build()
            }.build()

    private fun login(
        client: OkHttpClient,
        scheduler: TestCoroutineScheduler,
    ) = ChatGptLogin(client, "https://auth.test", StandardTestDispatcher(scheduler))

    @Test
    fun `an approved code is exchanged for tokens that name the account`() =
        runTest {
            val login = login(client(), testScheduler)
            val code = login.requestCode()
            assertEquals("BB4Z-SVECM", code.userCode)
            assertEquals("https://auth.test/codex/device", code.verificationUrl)

            val tokens = login.awaitApproval(code)
            assertEquals("acct-1", tokens.accountId)
            assertEquals("pro", tokens.plan)
            assertEquals("freefall@example.test", tokens.email)
            assertEquals("refresh-2", tokens.refreshToken)
            assertEquals(2000000000L * 1000, tokens.expiresAt)
            val exchange = sent.getValue("/oauth/token")
            assertTrue(exchange.contains("grant_type=authorization_code"))
            assertTrue(exchange.contains("code_verifier=ver"))
            assertTrue(exchange.contains("redirect_uri=https%3A%2F%2Fauth.test%2Fdeviceauth%2Fcallback"))
        }

    @Test
    fun `a refresh that returns no new refresh token keeps the one already held`() =
        runTest {
            val login =
                login(
                    client("/oauth/token" to (200 to """{"id_token":"$token","access_token":"$token"}""")),
                    testScheduler,
                )
            val previous =
                ChatGptTokens(token, "stale", "refresh-1", "acct-1", "freefall@example.test", "pro", 0)
            val refreshed = login.refresh(previous)
            assertEquals("refresh-1", refreshed.refreshToken)
            assertEquals(token, refreshed.accessToken)
        }

    @Test
    fun `a poll that cannot reach the account keeps waiting for approval`() =
        runTest {
            unreachablePolls = 2
            pendingPolls = 1
            val login = login(client(), testScheduler)
            val code = login.requestCode()
            val tokens = login.awaitApproval(code)
            assertEquals("acct-1", tokens.accountId)
            assertEquals(4, tokenPolls)
        }

    @Test
    fun `a sign-in that never reaches the account reports the network failure`() =
        runTest {
            unreachablePolls = Int.MAX_VALUE
            val login = login(client(), testScheduler)
            val code = login.requestCode()
            val error = runCatching { login.awaitApproval(code) }.exceptionOrNull()
            assertTrue(error is IOException)
        }

    @Test
    fun `refresh falls back to access_token claims, expires_in, and previous metadata and treats 5xx as transient`() =
        runTest {
            val opaqueAccess = "opaque-access-token"
            val login =
                login(
                    client("/oauth/token" to (200 to """{"access_token":"$opaqueAccess","expires_in":3600}""")),
                    testScheduler,
                )
            val previous =
                ChatGptTokens("", "old", "refresh-1", "acct-prev", "prev@example.test", "plus", 1000L)
            val refreshed = login.refresh(previous)
            assertEquals(opaqueAccess, refreshed.accessToken)
            assertEquals("acct-prev", refreshed.accountId)
            assertEquals("prev@example.test", refreshed.email)
            assertEquals("plus", refreshed.plan)
            assertTrue(refreshed.expiresAt > System.currentTimeMillis())

            val outageLogin =
                login(
                    client("/oauth/token" to (503 to """{"error":{"message":"backend outage for refresh-1"}}""")),
                    testScheduler,
                )
            val err = runCatching { outageLogin.refresh(previous) }.exceptionOrNull()
            assertTrue(err is IOException)
            assertTrue(err!!.message.orEmpty().contains("<redacted>"))
            assertTrue(!err.message.orEmpty().contains("refresh-1"))
        }

    @Test
    fun `pkce session builds exact 8-parameter OpenAI authorize URL and redacts secrets`() {
        val session = generateChatGptPkceSession(random = Random(42L))
        assertEquals(43, session.codeVerifier.length)
        assertEquals(32, session.state.length)
        assertEquals(computePkceCodeChallenge(session.codeVerifier), session.codeChallenge)
        assertFalse(session.codeVerifier.contains('='))
        assertFalse(session.codeChallenge.contains('='))
        assertFalse(session.toString().contains(session.codeVerifier))
        assertFalse(session.toString().contains(session.state))

        val expectedPrefix =
            "https://auth.openai.com/oauth/authorize?" +
                "response_type=code" +
                "&client_id=app_EMoamEEZ73f0CkXaXp7hrann" +
                "&redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback" +
                "&scope=openid%20profile%20email%20offline_access" +
                "&code_challenge=${session.codeChallenge}" +
                "&code_challenge_method=S256" +
                "&id_token_add_issuer=true" +
                "&state=${session.state}"
        assertEquals(expectedPrefix, session.authorizeUrl)
    }

    @Test
    fun `callback parser accepts all five dsh-pure formats and rejects malformed or mismatched inputs`() {
        val state = "0123456789abcdef0123456789abcdef"
        for (input in listOf(
            "http://localhost:1455/auth/callback?code=abc123&state=$state",
            "http://localhost:1455/auth/callback?code=abc123&state=$state#frag",
            "localhost:1455/auth/callback?code=abc123&state=$state",
            "/auth/callback?code=abc123&state=$state",
            "?code=abc123&state=$state",
            "code=abc123&state=$state",
        )) {
            val parsed = parseCallbackInput(input, expectedState = state)
            assertEquals(input, "abc123", parsed.code)
            assertEquals(input, state, parsed.state)
        }

        val cases =
            listOf(
                "" to "empty_callback",
                "http://localhost:1455/auth/callback?code=a b&state=$state" to "invalid_callback",
                "http://localhost:1455/other?code=abc&state=$state" to "invalid_path",
                "localhost:1455?code=abc&state=$state" to "invalid_path",
                "code=abc&state=wrongstate" to "state_mismatch",
                "state=$state" to "missing_code",
                "error=access_denied&error_description=User+cancelled&state=$state" to "oauth_error",
            )
        for ((bad, expectedCode) in cases) {
            val err = runCatching { parseCallbackInput(bad, expectedState = state) }.exceptionOrNull() as? ChatGptAuthException
            assertNotNull("expected ChatGptAuthException for $bad", err)
            assertEquals(bad, expectedCode, err!!.code)
        }
    }

    @Test
    fun `browser PKCE sign-in receives loopback callback and exchanges code for tokens`() =
        runBlocking {
            var saved: ChatGptTokens? = null
            var launchedUrl: String? = null
            var boundPort = 0
            val session = generateChatGptPkceSession(random = Random(7L))
            val signIn =
                ChatGptSignIn(
                    login = ChatGptLogin(client(), "https://auth.test", Dispatchers.IO),
                    save = { saved = it },
                    callbackPort = 0,
                    sessionFactory = { session },
                    startCallbackServer = { state, port ->
                        ChatGptCallbackServer.start(state, port).also { boundPort = it.boundPort }
                    },
                )

            val job =
                async(Dispatchers.Default) {
                    signIn.runBrowserSignIn { url ->
                        launchedUrl = url
                        true
                    }
                }
            while (signIn.state.value !is SignInState.WaitingForBrowser) {
                kotlinx.coroutines.delay(10)
            }
            assertEquals(session.authorizeUrl, launchedUrl)
            assertTrue(boundPort > 0)

            val probeClient = OkHttpClient()
            probeClient
                .newCall(
                    Request
                        .Builder()
                        .url("http://127.0.0.1:$boundPort/favicon.ico")
                        .get()
                        .build(),
                ).execute()
                .use { assertEquals(204, it.code) }

            probeClient
                .newCall(
                    Request
                        .Builder()
                        .url("http://127.0.0.1:$boundPort/wrong")
                        .get()
                        .build(),
                ).execute()
                .use { assertEquals(404, it.code) }

            // Wrong state returns 400 and keeps server listening.
            probeClient
                .newCall(
                    Request
                        .Builder()
                        .url("http://127.0.0.1:$boundPort/auth/callback?code=bad&state=wrong")
                        .get()
                        .build(),
                ).execute()
                .use { assertEquals(400, it.code) }

            // Valid callback returns 200 HTML and completes token exchange.
            probeClient
                .newCall(
                    Request
                        .Builder()
                        .url("http://127.0.0.1:$boundPort/auth/callback?code=pkce-code-9&state=${session.state}")
                        .get()
                        .build(),
                ).execute()
                .use { resp ->
                    assertEquals(200, resp.code)
                    assertTrue(resp.body.string().contains("Freefall"))
                }

            assertTrue(job.await())
            assertEquals(SignInState.Idle, signIn.state.value)
            assertNotNull(saved)
            assertEquals("acct-1", saved!!.accountId)
            assertEquals("pro", saved!!.plan)
            val exchange = sent.getValue("/oauth/token")
            assertTrue(exchange.contains("grant_type=authorization_code"))
            assertTrue(exchange.contains("code=pkce-code-9"))
            assertTrue(exchange.contains("code_verifier=${session.codeVerifier}"))
            assertTrue(exchange.contains("redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback"))
        }

    @Test
    fun `manual callback paste completes sign-in even when callback port is busy`() =
        runBlocking {
            var saved: ChatGptTokens? = null
            val session = generateChatGptPkceSession(random = Random(99L))
            val signIn =
                ChatGptSignIn(
                    login = ChatGptLogin(client(), "https://auth.test", Dispatchers.IO),
                    save = { saved = it },
                    callbackPort = 1455,
                    sessionFactory = { session },
                    startCallbackServer = { _, _ -> throw IOException("port busy") },
                )

            assertFalse(signIn.runBrowserSignIn { true })
            val waiting = signIn.state.value as SignInState.WaitingForBrowser
            assertFalse(waiting.callbackListening)
            assertTrue(waiting.browserLaunched)

            // Invalid paste keeps WaitingForBrowser with inline error.
            assertFalse(signIn.submitCallbackInput("http://localhost:1455/auth/callback?code=x&state=wrong"))
            val withErr = signIn.state.value as SignInState.WaitingForBrowser
            assertNotNull(withErr.errorMessage)

            // Valid pasted URL completes sign-in.
            assertTrue(signIn.submitCallbackInput("http://localhost:1455/auth/callback?code=manual-code&state=${session.state}"))
            assertEquals(SignInState.Idle, signIn.state.value)
            assertEquals("acct-1", saved?.accountId)
            assertTrue(sent.getValue("/oauth/token").contains("code=manual-code"))
        }

    @Test
    fun `oauth error callback and reset cancel cleanly`() =
        runBlocking {
            var boundPort = 0
            val session = generateChatGptPkceSession(random = Random(123L))
            val signIn =
                ChatGptSignIn(
                    login = ChatGptLogin(client(), "https://auth.test", Dispatchers.IO),
                    save = { error("should not save") },
                    callbackPort = 0,
                    sessionFactory = { session },
                    startCallbackServer = { state, port ->
                        ChatGptCallbackServer.start(state, port).also { boundPort = it.boundPort }
                    },
                )

            val job = async(Dispatchers.Default) { signIn.runBrowserSignIn { true } }
            while (signIn.state.value !is SignInState.WaitingForBrowser) {
                kotlinx.coroutines.delay(10)
            }
            OkHttpClient()
                .newCall(
                    Request
                        .Builder()
                        .url("http://127.0.0.1:$boundPort/auth/callback?error=access_denied&error_description=User+denied")
                        .get()
                        .build(),
                ).execute()
                .use { assertEquals(400, it.code) }

            assertFalse(job.await())
            val state = signIn.state.value as SignInState.WaitingForBrowser
            assertTrue(state.errorMessage.orEmpty().contains("access_denied"))

            signIn.reset()
            assertEquals(SignInState.Idle, signIn.state.value)
        }
}
