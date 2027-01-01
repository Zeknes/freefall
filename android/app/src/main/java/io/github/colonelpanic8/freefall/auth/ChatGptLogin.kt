package io.github.colonelpanic8.freefall.auth

import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.put
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import okio.ByteString.Companion.decodeBase64
import java.io.IOException
import java.net.URI
import java.net.URLDecoder
import java.net.URLEncoder
import java.security.MessageDigest
import java.security.SecureRandom
import java.util.Base64
import java.util.Random
import java.util.concurrent.TimeUnit

object ChatGpt {
    const val CLIENT_ID = "app_EMoamEEZ73f0CkXaXp7hrann"
    const val ISSUER = "https://auth.openai.com"
    const val ORIGINATOR = "freefall"
    const val CALLBACK_PORT = 1455
    const val CALLBACK_PATH = "/auth/callback"
    const val REDIRECT_URI = "http://localhost:1455/auth/callback"
    const val SCOPE = "openid profile email offline_access"
}

class ChatGptAuthException(
    val code: String,
    override val message: String,
) : IllegalStateException(message)

data class ChatGptPkceSession(
    val codeVerifier: String,
    val codeChallenge: String,
    val state: String,
    val authorizeUrl: String,
) {
    override fun toString(): String = "ChatGptPkceSession(state=[redacted], challengeLen=${codeChallenge.length})"
}

data class ChatGptCallbackResult(
    val code: String,
    val state: String,
) {
    override fun toString(): String = "ChatGptCallbackResult(code=[redacted], state=[redacted])"
}

/** RFC 3986 percent-encoding: unreserved bytes stay literal, spaces become `%20`, other UTF-8 bytes use uppercase `%XX`. */
internal fun rfc3986Encode(input: String): String {
    val bytes = input.toByteArray(Charsets.UTF_8)
    val out = StringBuilder(bytes.size)
    for (byte in bytes) {
        val b = byte.toInt() and 0xFF
        val unreserved =
            (b in 0x41..0x5A) ||
                (b in 0x61..0x7A) ||
                (b in 0x30..0x39) ||
                b == 0x2D ||
                b == 0x2E ||
                b == 0x5F ||
                b == 0x7E
        if (unreserved) {
            out.append(b.toChar())
        } else {
            out.append('%')
            out.append("0123456789ABCDEF"[b ushr 4])
            out.append("0123456789ABCDEF"[b and 0x0F])
        }
    }
    return out.toString()
}

/** Computes RFC 7636 S256 code challenge from an ASCII [codeVerifier]. */
internal fun computePkceCodeChallenge(codeVerifier: String): String {
    val digest = MessageDigest.getInstance("SHA-256").digest(codeVerifier.toByteArray(Charsets.US_ASCII))
    return Base64.getUrlEncoder().withoutPadding().encodeToString(digest)
}

/** Builds the 8-parameter OpenAI OAuth authorize URL matching dsh-pure. */
fun buildChatGptAuthorizeUrl(
    codeChallenge: String,
    state: String,
    issuer: String = ChatGpt.ISSUER,
    redirectUri: String = ChatGpt.REDIRECT_URI,
): String {
    val params =
        listOf(
            "response_type" to "code",
            "client_id" to ChatGpt.CLIENT_ID,
            "redirect_uri" to redirectUri,
            "scope" to ChatGpt.SCOPE,
            "code_challenge" to codeChallenge,
            "code_challenge_method" to "S256",
            "id_token_add_issuer" to "true",
            "state" to state,
        )
    val query = params.joinToString("&") { (k, v) -> "${rfc3986Encode(k)}=${rfc3986Encode(v)}" }
    return "$issuer/oauth/authorize?$query"
}

/** Generates a fresh PKCE S256 session (32-byte verifier -> 43 chars, 16-byte hex state). */
fun generateChatGptPkceSession(
    random: Random = SecureRandom(),
    issuer: String = ChatGpt.ISSUER,
    redirectUri: String = ChatGpt.REDIRECT_URI,
): ChatGptPkceSession {
    val verifierBytes = ByteArray(32)
    random.nextBytes(verifierBytes)
    val codeVerifier = Base64.getUrlEncoder().withoutPadding().encodeToString(verifierBytes)
    val codeChallenge = computePkceCodeChallenge(codeVerifier)
    val stateBytes = ByteArray(16)
    random.nextBytes(stateBytes)
    val state = stateBytes.joinToString("") { "%02x".format(it) }
    val authorizeUrl = buildChatGptAuthorizeUrl(codeChallenge, state, issuer = issuer, redirectUri = redirectUri)
    return ChatGptPkceSession(
        codeVerifier = codeVerifier,
        codeChallenge = codeChallenge,
        state = state,
        authorizeUrl = authorizeUrl,
    )
}

/**
 * Parses a manually pasted callback URL or query string against [expectedState].
 * Accepts full URL, host+path, path+query, leading `?`, or bare `code=...&state=...`.
 */
fun parseCallbackInput(
    input: String,
    expectedState: String,
): ChatGptCallbackResult {
    val trimmed = input.trim()
    if (trimmed.isEmpty()) {
        throw ChatGptAuthException("empty_callback", "Callback URL is empty.")
    }
    if (trimmed.any(Char::isWhitespace)) {
        throw ChatGptAuthException("invalid_callback", "Callback URL must not contain whitespace.")
    }
    val hashIndex = trimmed.indexOf('#')
    val withoutFragment = if (hashIndex >= 0) trimmed.substring(0, hashIndex) else trimmed
    if (withoutFragment.isEmpty()) {
        throw ChatGptAuthException("empty_callback", "Callback URL is empty.")
    }

    val rawQuery =
        when {
            withoutFragment.startsWith("?") -> {
                withoutFragment.substring(1)
            }

            withoutFragment.startsWith("/") -> {
                val q = withoutFragment.indexOf('?')
                val path = if (q >= 0) withoutFragment.substring(0, q) else withoutFragment
                if (path != ChatGpt.CALLBACK_PATH) {
                    throw ChatGptAuthException("invalid_path", "Callback path must be ${ChatGpt.CALLBACK_PATH}.")
                }
                if (q >= 0) withoutFragment.substring(q + 1) else ""
            }

            withoutFragment.contains("://") -> {
                val uri =
                    runCatching { URI(withoutFragment) }.getOrNull()
                        ?: throw ChatGptAuthException("invalid_callback", "Could not parse callback URL.")
                val scheme = uri.scheme?.lowercase()
                if (scheme != "http" && scheme != "https") {
                    throw ChatGptAuthException("invalid_callback", "Callback URL must use http or https.")
                }
                if (uri.rawPath != ChatGpt.CALLBACK_PATH) {
                    throw ChatGptAuthException("invalid_path", "Callback path must be ${ChatGpt.CALLBACK_PATH}.")
                }
                uri.rawQuery.orEmpty()
            }

            else -> {
                val q = withoutFragment.indexOf('?')
                val beforeQuery = if (q >= 0) withoutFragment.substring(0, q) else withoutFragment
                when {
                    beforeQuery.contains('/') -> {
                        val uri =
                            runCatching { URI("http://$withoutFragment") }.getOrNull()
                                ?: throw ChatGptAuthException("invalid_path", "Callback path must be ${ChatGpt.CALLBACK_PATH}.")
                        if (uri.host.isNullOrEmpty() || uri.rawPath != ChatGpt.CALLBACK_PATH) {
                            throw ChatGptAuthException("invalid_path", "Callback path must be ${ChatGpt.CALLBACK_PATH}.")
                        }
                        uri.rawQuery.orEmpty()
                    }

                    q >= 0 -> {
                        throw ChatGptAuthException("invalid_path", "Callback path must be ${ChatGpt.CALLBACK_PATH}.")
                    }

                    withoutFragment.contains('=') -> {
                        withoutFragment
                    }

                    else -> {
                        throw ChatGptAuthException("invalid_callback", "Unrecognized callback URL.")
                    }
                }
            }
        }
    return parseCallbackQuery(rawQuery, expectedState = expectedState)
}

fun parseCallbackQuery(
    rawQuery: String,
    expectedState: String,
): ChatGptCallbackResult {
    val values = LinkedHashMap<String, String>()
    for (pair in rawQuery.split('&')) {
        if (pair.isEmpty()) continue
        val eq = pair.indexOf('=')
        val rawKey = if (eq >= 0) pair.substring(0, eq) else pair
        val rawVal = if (eq >= 0) pair.substring(eq + 1) else ""
        try {
            val key = URLDecoder.decode(rawKey, "UTF-8")
            val value = URLDecoder.decode(rawVal, "UTF-8")
            values[key] = value
        } catch (_: IllegalArgumentException) {
            throw ChatGptAuthException("invalid_callback", "Callback query encoding is invalid.")
        }
    }

    val error = values["error"]?.trim().orEmpty()
    if (error.isNotEmpty()) {
        val description = values["error_description"]?.trim().orEmpty()
        val detail = if (description.isNotEmpty()) "$error: $description" else error
        throw ChatGptAuthException("oauth_error", sanitizeAuthText(detail))
    }

    val code = values["code"]?.trim().orEmpty()
    if (code.isEmpty()) {
        throw ChatGptAuthException("missing_code", "Callback is missing authorization code.")
    }

    val state = values["state"]?.trim().orEmpty()
    if (state.isEmpty() || state != expectedState) {
        throw ChatGptAuthException("state_mismatch", "Callback state check failed. Start sign-in again.")
    }

    return ChatGptCallbackResult(code = code, state = state)
}

fun interface ChatGptTokenSource {
    suspend fun current(): ChatGptTokens
}

class SubscriptionAccess(
    private val tokens: ChatGptTokenSource,
) {
    suspend fun current(): ChatGptTokens = tokens.current()

    suspend fun authorize(builder: Request.Builder): Request.Builder = authorize(builder, tokens.current())

    fun authorize(
        builder: Request.Builder,
        current: ChatGptTokens,
    ): Request.Builder {
        builder.header("Authorization", "Bearer ${current.accessToken}")
        builder.header("originator", ChatGpt.ORIGINATOR)
        current.accountId?.takeIf { it.isNotBlank() }?.let { builder.header("chatgpt-account-id", it) }
        return builder
    }
}

data class ChatGptDeviceCode(
    val userCode: String,
    val verificationUrl: String,
    val deviceAuthId: String,
    val pollSeconds: Long,
)

data class ChatGptTokens(
    val idToken: String,
    val accessToken: String,
    val refreshToken: String,
    val accountId: String?,
    val email: String?,
    val plan: String?,
    val expiresAt: Long,
)

/**
 * Device-code login: asks for a one-time code, the user approves it in a browser,
 * and polls until OpenAI issues OAuth tokens.
 */
class ChatGptLogin(
    private val client: OkHttpClient = signInClient(),
    private val issuer: String = ChatGpt.ISSUER,
    private val ioDispatcher: CoroutineDispatcher = Dispatchers.IO,
) {
    private val json = Json { ignoreUnknownKeys = true }

    suspend fun requestCode(): ChatGptDeviceCode {
        val body = buildJsonObject { put("client_id", ChatGpt.CLIENT_ID) }
        val response =
            postJson("$issuer/api/accounts/deviceauth/usercode", body) { code, text ->
                check(code != 404) { "This account cannot sign in by device code." }
                error(authErrorMessage(code, text))
            }
        val interval = (response.str("interval")?.trim()?.toLongOrNull() ?: 5L).coerceIn(1L, 60L)
        return ChatGptDeviceCode(
            userCode = checkNotNull(response.str("user_code")?.takeIf { it.isNotBlank() }) { "The account returned no sign-in code." },
            verificationUrl = "$issuer/codex/device",
            deviceAuthId =
                checkNotNull(response.str("device_auth_id")?.takeIf { it.isNotBlank() }) { "The account returned no sign-in code." },
            pollSeconds = interval,
        )
    }

    suspend fun awaitApproval(code: ChatGptDeviceCode): ChatGptTokens {
        val attempts = (APPROVAL_WINDOW_SECONDS / code.pollSeconds).coerceAtLeast(1)
        val body =
            buildJsonObject {
                put("device_auth_id", code.deviceAuthId)
                put("user_code", code.userCode)
            }
        var reached = false
        var unreachable: IOException? = null
        repeat(attempts.toInt()) {
            var pending = false
            val granted =
                try {
                    postJson("$issuer/api/accounts/deviceauth/token", body) { status, text ->
                        if (status == 403 || status == 404) {
                            pending = true
                            JsonObject(emptyMap())
                        } else {
                            error(authErrorMessage(status, text))
                        }
                    }.also { reached = true }
                } catch (error: IOException) {
                    unreachable = error
                    pending = true
                    JsonObject(emptyMap())
                }
            if (!pending) return exchange(granted)
            delay(code.pollSeconds * 1000)
        }
        unreachable?.takeUnless { reached }?.let { throw it }
        error("That sign-in code expired before it was approved.")
    }

    suspend fun exchangePkceCode(
        code: String,
        codeVerifier: String,
        redirectUri: String = ChatGpt.REDIRECT_URI,
    ): ChatGptTokens {
        check(code.isNotBlank()) { "The account returned no authorization code." }
        check(codeVerifier.isNotBlank()) { "The account returned no PKCE verifier." }
        val form =
            listOf(
                "grant_type" to "authorization_code",
                "client_id" to ChatGpt.CLIENT_ID,
                "code" to code,
                "redirect_uri" to redirectUri,
                "code_verifier" to codeVerifier,
            ).joinToString("&") { (key, value) -> "$key=${URLEncoder.encode(value, "UTF-8")}" }
        val request =
            Request
                .Builder()
                .url("$issuer/oauth/token")
                .header("Accept", "application/json")
                .post(form.toRequestBody("application/x-www-form-urlencoded".toMediaType()))
                .build()
        return tokens(
            execute(request) { status, text ->
                error(authErrorMessage(status, text, secrets = listOf(code, codeVerifier)))
            },
            previous = null,
        )
    }

    private suspend fun exchange(granted: JsonObject): ChatGptTokens {
        val code =
            checkNotNull(granted.str("authorization_code")?.takeIf { it.isNotBlank() }) {
                "The account returned no authorization code."
            }
        val verifier =
            checkNotNull(granted.str("code_verifier")?.takeIf { it.isNotBlank() }) {
                "The account returned no PKCE verifier."
            }
        return exchangePkceCode(code = code, codeVerifier = verifier, redirectUri = "$issuer/deviceauth/callback")
    }

    suspend fun refresh(previous: ChatGptTokens): ChatGptTokens {
        check(previous.refreshToken.isNotBlank()) { "That ChatGPT sign-in has expired. Sign in again." }
        val body =
            buildJsonObject {
                put("client_id", ChatGpt.CLIENT_ID)
                put("grant_type", "refresh_token")
                put("refresh_token", previous.refreshToken)
            }
        val response =
            postJson("$issuer/oauth/token", body) { code, text ->
                val message =
                    authErrorMessage(
                        code,
                        text,
                        secrets = listOf(previous.refreshToken, previous.accessToken, previous.idToken),
                    )
                if (code == 429 || code >= 500) throw IOException(message)
                error(message)
            }
        return tokens(response, previous)
    }

    private fun tokens(
        response: JsonObject,
        previous: ChatGptTokens?,
    ): ChatGptTokens {
        val idToken = response.str("id_token")?.takeIf { it.isNotBlank() } ?: previous?.idToken.orEmpty()
        val accessToken = response.str("access_token")?.takeIf { it.isNotBlank() } ?: previous?.accessToken
        check(accessToken != null) { "The account returned no usable tokens." }
        val idClaims = idToken.takeIf { it.isNotBlank() }?.let(::chatGptClaims)
        val accessClaims = chatGptClaims(accessToken)
        val expiresInMillis =
            (response["expires_in"] as? JsonPrimitive)
                ?.content
                ?.toLongOrNull()
                ?.takeIf { it > 0L }
                ?.times(1000L)
        val expiresAt =
            expiryOf(accessToken)
                ?: expiresInMillis?.let { System.currentTimeMillis() + it }
                ?: previous?.expiresAt
                ?: 0L
        return ChatGptTokens(
            idToken = idToken,
            accessToken = accessToken,
            refreshToken = response.str("refresh_token")?.takeIf { it.isNotBlank() } ?: previous?.refreshToken.orEmpty(),
            accountId = idClaims?.accountId ?: accessClaims.accountId ?: previous?.accountId,
            email = idClaims?.email ?: accessClaims.email ?: previous?.email,
            plan = idClaims?.plan ?: accessClaims.plan ?: previous?.plan,
            expiresAt = expiresAt,
        )
    }

    private suspend fun postJson(
        url: String,
        body: JsonObject,
        onFailure: (Int, String) -> JsonObject,
    ): JsonObject {
        val request =
            Request
                .Builder()
                .url(url)
                .post(body.toString().toRequestBody("application/json".toMediaType()))
                .build()
        return execute(request, onFailure)
    }

    private suspend fun execute(
        request: Request,
        onFailure: (Int, String) -> JsonObject,
    ): JsonObject =
        withContext(ioDispatcher) {
            client.newCall(request).awaitResponse { response ->
                val text = response.body.string()
                if (!response.isSuccessful) return@awaitResponse onFailure(response.code, text)
                runCatching { json.parseToJsonElement(text).jsonObject }
                    .getOrElse { error("The account returned an unreadable sign-in response.") }
            }
        }

    private companion object {
        const val APPROVAL_WINDOW_SECONDS = 15L * 60
    }
}

private fun signInClient(): OkHttpClient =
    OkHttpClient
        .Builder()
        .retryOnConnectionFailure(false)
        .followRedirects(false)
        .callTimeout(20, TimeUnit.SECONDS)
        .build()

internal class ChatGptClaims(
    val accountId: String?,
    val email: String?,
    val plan: String?,
)

internal fun chatGptClaims(idToken: String): ChatGptClaims {
    val claims = jwtClaims(idToken) ?: return ChatGptClaims(null, null, null)
    val auth = claims.obj("https://api.openai.com/auth")
    return ChatGptClaims(
        accountId = auth?.str("chatgpt_account_id"),
        email = claims.str("email") ?: claims.obj("https://api.openai.com/profile")?.str("email"),
        plan = auth?.str("chatgpt_plan_type"),
    )
}

internal fun expiryOf(jwt: String): Long? = (jwtClaims(jwt)?.get("exp") as? JsonPrimitive)?.content?.toLongOrNull()?.times(1000)

private fun jwtClaims(jwt: String): JsonObject? {
    val payload = jwt.split(".").getOrNull(1) ?: return null
    val decoded = payload.decodeBase64()?.utf8() ?: return null
    return runCatching { Json.parseToJsonElement(decoded).jsonObject }.getOrNull()
}

internal fun authErrorMessage(
    code: Int,
    body: String,
    secrets: List<String> = emptyList(),
): String {
    val parsed = runCatching { Json.parseToJsonElement(body).jsonObject }.getOrNull()
    val raw =
        parsed?.str("error_description")
            ?: parsed?.str("detail")
            ?: parsed?.obj("error")?.str("message")
            ?: parsed?.str("error")
            ?: body
    val sanitized = sanitizeAuthText(redactSecrets(raw, secrets)).take(200)
    return if (sanitized.isEmpty()) "ChatGPT sign-in failed ($code)." else "ChatGPT sign-in failed ($code): $sanitized"
}

private fun redactSecrets(
    text: String,
    secrets: List<String>,
): String {
    var result = text
    for (secret in secrets) {
        if (secret.length >= 4) result = result.replace(secret, "<redacted>")
    }
    return result
}

private fun sanitizeAuthText(text: String): String =
    text
        .replace(Regex("[\\p{Cc}\\p{Cf}]"), " ")
        .replace(Regex("\\s+"), " ")
        .trim()
