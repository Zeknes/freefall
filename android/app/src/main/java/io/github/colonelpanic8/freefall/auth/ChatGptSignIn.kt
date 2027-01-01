package io.github.colonelpanic8.freefall.auth

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.io.IOException

sealed interface SignInState {
    data object Idle : SignInState

    data object Requesting : SignInState

    data class WaitingForBrowser(
        val authorizeUrl: String,
        val callbackListening: Boolean,
        val browserLaunched: Boolean,
        val notice: String,
        val exchanging: Boolean = false,
        val errorMessage: String? = null,
    ) : SignInState

    data class Waiting(
        val userCode: String,
        val verificationUrl: String,
    ) : SignInState

    data class Failed(
        val message: String,
    ) : SignInState
}

class ChatGptSignIn(
    private val login: ChatGptLogin = ChatGptLogin(),
    private val save: (ChatGptTokens) -> Unit,
    private val callbackPort: Int = ChatGpt.CALLBACK_PORT,
    private val sessionFactory: () -> ChatGptPkceSession = ::generateChatGptPkceSession,
    private val startCallbackServer: (String, Int) -> ChatGptCallbackServer = ChatGptCallbackServer::start,
) {
    private val lock = Any()
    private val mutable = MutableStateFlow<SignInState>(SignInState.Idle)
    val state: StateFlow<SignInState> = mutable.asStateFlow()

    private var pendingPkce: ChatGptPkceSession? = null
    private var callbackServer: ChatGptCallbackServer? = null

    /**
     * Primary browser OAuth PKCE flow aligned with dsh-pure:
     * binds `127.0.0.1:1455` (when available), opens the external browser, and awaits either the
     * automatic loopback callback or a manually pasted callback URL via [submitCallbackInput].
     */
    suspend fun runBrowserSignIn(launchBrowser: (String) -> Boolean): Boolean {
        closeCallbackServer()
        val session = sessionFactory()
        val server =
            try {
                startCallbackServer(session.state, callbackPort)
            } catch (_: IOException) {
                null
            } catch (_: SecurityException) {
                null
            }
        synchronized(lock) {
            pendingPkce = session
            callbackServer = server
        }
        val launched = runCatching { launchBrowser(session.authorizeUrl) }.getOrDefault(false)
        val notice =
            when {
                server == null -> {
                    "Local callback port $callbackPort is unavailable. Sign in in your browser, then paste the callback URL below."
                }

                launched -> {
                    "Opened your browser. After signing in, Freefall completes automatically—or paste the callback URL below."
                }

                else -> {
                    "Could not open a browser automatically. Copy the link below to sign in, then paste the callback URL."
                }
            }
        mutable.value =
            SignInState.WaitingForBrowser(
                authorizeUrl = session.authorizeUrl,
                callbackListening = server != null,
                browserLaunched = launched,
                notice = notice,
            )
        if (server == null) {
            return false
        }
        return try {
            val callback = server.result.await()
            if (!isCurrentSession(session)) return false
            exchangeAndSave(session, callback.code)
        } catch (error: CancellationException) {
            throw error
        } catch (error: ChatGptAuthException) {
            if (error.code == "cancelled" || !isCurrentSession(session)) return false
            setBrowserError(session, error.message)
            false
        } catch (_: IOException) {
            if (!isCurrentSession(session)) return false
            setBrowserError(session, "ChatGPT sign-in could not reach the network.")
            false
        } catch (error: IllegalStateException) {
            if (!isCurrentSession(session)) return false
            setBrowserError(session, error.message ?: "ChatGPT sign-in failed.")
            false
        } catch (error: IllegalArgumentException) {
            if (!isCurrentSession(session)) return false
            setBrowserError(session, error.message ?: "ChatGPT sign-in failed.")
            false
        } finally {
            closeCallbackServerIf(server)
        }
    }

    /** Completes an in-progress browser PKCE sign-in from a manually pasted callback URL or query. */
    suspend fun submitCallbackInput(input: String): Boolean {
        val session =
            synchronized(lock) { pendingPkce }
                ?: run {
                    mutable.value = SignInState.Failed("Start browser sign-in before pasting a callback link.")
                    return false
                }
        val callback =
            try {
                parseCallbackInput(input, expectedState = session.state)
            } catch (error: ChatGptAuthException) {
                setBrowserError(session, error.message)
                return false
            }
        return try {
            val ok = exchangeAndSave(session, callback.code)
            if (ok) closeCallbackServer()
            ok
        } catch (error: CancellationException) {
            throw error
        } catch (error: IllegalStateException) {
            if (isCurrentSession(session)) setBrowserError(session, error.message ?: "ChatGPT sign-in failed.")
            false
        } catch (error: IllegalArgumentException) {
            if (isCurrentSession(session)) setBrowserError(session, error.message ?: "ChatGPT sign-in failed.")
            false
        } catch (_: IOException) {
            if (isCurrentSession(session)) setBrowserError(session, "ChatGPT sign-in could not reach the network.")
            false
        }
    }

    private suspend fun exchangeAndSave(
        session: ChatGptPkceSession,
        code: String,
    ): Boolean {
        val current = mutable.value as? SignInState.WaitingForBrowser
        if (current != null) {
            mutable.value = current.copy(exchanging = true, callbackListening = false, errorMessage = null)
        }
        val tokens = login.exchangePkceCode(code = code, codeVerifier = session.codeVerifier)
        if (!isCurrentSession(session)) return false
        save(tokens)
        clearPendingSession()
        mutable.value = SignInState.Idle
        return true
    }

    private fun setBrowserError(
        session: ChatGptPkceSession,
        message: String,
    ) {
        if (!isCurrentSession(session)) return
        val current = mutable.value as? SignInState.WaitingForBrowser
        mutable.value =
            current?.copy(exchanging = false, errorMessage = message)
                ?: SignInState.Failed(message)
    }

    private fun isCurrentSession(session: ChatGptPkceSession): Boolean = synchronized(lock) { pendingPkce === session }

    private fun clearPendingSession() {
        val server =
            synchronized(lock) {
                pendingPkce = null
                val s = callbackServer
                callbackServer = null
                s
            }
        server?.close()
    }

    private fun closeCallbackServer() {
        val server =
            synchronized(lock) {
                val s = callbackServer
                callbackServer = null
                s
            }
        server?.close()
    }

    private fun closeCallbackServerIf(target: ChatGptCallbackServer) {
        val shouldClose =
            synchronized(lock) {
                if (callbackServer === target) {
                    callbackServer = null
                    true
                } else {
                    false
                }
            }
        if (shouldClose) target.close()
    }

    /** Fallback device-code flow. */
    suspend fun run(): Boolean {
        clearPendingSession()
        mutable.value = SignInState.Requesting
        val code =
            try {
                login.requestCode()
            } catch (error: IllegalStateException) {
                mutable.value = SignInState.Failed(error.message ?: "ChatGPT sign-in failed.")
                return false
            } catch (error: IllegalArgumentException) {
                mutable.value = SignInState.Failed(error.message ?: "ChatGPT sign-in failed.")
                return false
            } catch (_: IOException) {
                mutable.value = SignInState.Failed("ChatGPT sign-in could not reach the network.")
                return false
            }
        mutable.value = SignInState.Waiting(code.userCode, code.verificationUrl)
        return try {
            save(login.awaitApproval(code))
            mutable.value = SignInState.Idle
            true
        } catch (error: IllegalStateException) {
            mutable.value = SignInState.Failed(error.message ?: "ChatGPT sign-in failed.")
            false
        } catch (error: IllegalArgumentException) {
            mutable.value = SignInState.Failed(error.message ?: "ChatGPT sign-in failed.")
            false
        } catch (_: IOException) {
            mutable.value = SignInState.Failed("ChatGPT sign-in could not reach the network.")
            false
        }
    }

    fun reset() {
        clearPendingSession()
        mutable.value = SignInState.Idle
    }
}
