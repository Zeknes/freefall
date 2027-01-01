package io.github.colonelpanic8.freefall.mcp

import io.github.colonelpanic8.freefall.data.LogLevel
import io.github.colonelpanic8.freefall.skydive.SessionOutcome
import io.github.colonelpanic8.freefall.skydive.SessionResult
import io.github.colonelpanic8.freefall.skydive.SkydiveAgent
import io.github.colonelpanic8.freefall.skydive.SkydiveSession
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.async
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.selects.select
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import java.util.UUID
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

interface RetainedOverlayHandle {
    fun clear()
}

data class OpenedMcpSession(
    val session: SkydiveSession,
    val retainInk: () -> RetainedOverlayHandle? = { null },
    val onClosed: () -> Unit = {},
)

interface McpSessionLauncher {
    fun isBusyExternally(): Boolean = false

    fun stopExternalSession(): Boolean = false

    fun statusInfo(): McpHostInfo

    suspend fun openSession(
        request: McpRunRequest,
        policy: McpExecutionPolicy,
    ): OpenedMcpSession
}

interface McpExecutionPolicy {
    val mode: McpRunMode
    val autoConfirm: Boolean

    fun onReply(text: String)

    fun onActionExecuted(record: McpActionRecord)

    fun onInkChanged(hasInk: Boolean)

    suspend fun requestConfirmation(request: McpPendingConfirmation): Boolean
}

data class McpServerState(
    val running: Boolean = false,
    val bindAddress: String = "127.0.0.1",
    val port: Int = DEFAULT_MCP_PORT,
    val authRequired: Boolean = false,
    val error: String? = null,
)

class McpSessionCoordinator(
    private val scope: CoroutineScope,
    private val launcher: McpSessionLauncher,
    private val confirmIdleTimeoutMs: Long = DEFAULT_CONFIRM_IDLE_TIMEOUT_MS,
    private val clockMs: () -> Long = System::currentTimeMillis,
    private val nanoTime: () -> Long = System::nanoTime,
    private val log: (LogLevel, String) -> Unit = { _, _ -> },
) {
    private val slotLock = Any()
    private val inkLock = Any()
    private val inkGeneration = AtomicLong(0L)
    private val stopMutex = Mutex()

    private var slot: SessionSlot = SessionSlot.Idle
    private var retainedInk: RetainedInkSlot? = null

    private data class ConfirmPromptEvent(
        val request: McpPendingConfirmation,
        val decision: CompletableDeferred<Boolean>,
    )

    private class RunAccumulator {
        private val replies = CopyOnWriteArrayList<String>()
        private val actions = CopyOnWriteArrayList<McpActionRecord>()

        @Volatile var hasInk: Boolean = false

        fun addReply(text: String) {
            val trimmed = text.trim()
            if (trimmed.isNotEmpty() && replies.lastOrNull() != trimmed) {
                replies.add(trimmed)
            }
        }

        fun addAction(record: McpActionRecord) {
            actions.add(record)
        }

        fun snapshotActions(): List<McpActionRecord> = actions.toList()

        fun replyText(fallback: String?): String =
            if (replies.isNotEmpty()) {
                replies.joinToString("\n")
            } else {
                fallback?.trim().orEmpty()
            }
    }

    private class ActiveRunContext(
        val sessionId: String,
        val mode: McpRunMode,
        val startedAtMs: Long,
        val keepInkSecs: Long,
        val accumulator: RunAccumulator,
        val confirmPrompts: Channel<ConfirmPromptEvent>,
        val stoppedByKillSwitch: AtomicBoolean,
        val killSignal: CompletableDeferred<Unit>,
        val finished: CompletableDeferred<Unit>,
        var agent: SkydiveAgent? = null,
        var opened: OpenedMcpSession? = null,
        var agentTask: Deferred<Result<SessionResult>>? = null,
    )

    private sealed interface SessionSlot {
        data object Idle : SessionSlot

        data class Running(
            val ctx: ActiveRunContext,
        ) : SessionSlot

        data class PendingConfirmation(
            val ctx: ActiveRunContext,
            val pending: McpPendingConfirmation,
            val decision: CompletableDeferred<Boolean>,
            val idleWatchdog: Job,
        ) : SessionSlot
    }

    private data class RetainedInkSlot(
        val generation: Long,
        val handle: RetainedOverlayHandle,
        val expiresAtMs: Long,
        val timerJob: Job,
    )

    fun status(
        bindAddress: String,
        port: Int,
        authRequired: Boolean,
    ): McpStatusSnapshot {
        val host = launcher.statusInfo()
        val now = clockMs()
        val remainingInkSecs =
            synchronized(inkLock) {
                retainedInk?.let { ((it.expiresAtMs - now).coerceAtLeast(0L) + 999L) / 1000L }
            }
        val (state, active) =
            synchronized(slotLock) {
                when (val current = slot) {
                    SessionSlot.Idle -> {
                        val s =
                            when {
                                launcher.isBusyExternally() -> "running"
                                remainingInkSecs != null -> "retaining_ink"
                                else -> "idle"
                            }
                        s to null
                    }

                    is SessionSlot.Running -> {
                        "running" to
                            McpActiveSessionStatus(
                                sessionId = current.ctx.sessionId,
                                mode = current.ctx.mode,
                                state = "running",
                                elapsedMs = (now - current.ctx.startedAtMs).coerceAtLeast(0L),
                                pendingConfirmation = null,
                            )
                    }

                    is SessionSlot.PendingConfirmation -> {
                        "needs_confirmation" to
                            McpActiveSessionStatus(
                                sessionId = current.ctx.sessionId,
                                mode = current.ctx.mode,
                                state = "needs_confirmation",
                                elapsedMs = (now - current.ctx.startedAtMs).coerceAtLeast(0L),
                                pendingConfirmation = current.pending,
                            )
                    }
                }
            }
        return McpStatusSnapshot(
            version = host.version,
            state = state,
            signedIn = host.signedIn,
            screenControlReady = host.screenControlReady,
            activeRoute = host.activeRoute,
            overlayGranted = host.overlayGranted,
            device = host.device,
            androidSdk = host.androidSdk,
            bindAddress = bindAddress,
            port = port,
            authRequired = authRequired,
            activeSession = active,
            retainedInkRemainingSecs = remainingInkSecs,
        )
    }

    suspend fun run(request: McpRunRequest): McpRunResponse {
        val sessionId = "android_ff_${UUID.randomUUID().toString().replace("-", "")}"
        val startedAtMs = clockMs()
        val accumulator = RunAccumulator()
        val confirmPrompts = Channel<ConfirmPromptEvent>(Channel.UNLIMITED)
        val ctx =
            ActiveRunContext(
                sessionId = sessionId,
                mode = request.mode,
                startedAtMs = startedAtMs,
                keepInkSecs = request.keepInkSecs,
                accumulator = accumulator,
                confirmPrompts = confirmPrompts,
                stoppedByKillSwitch = AtomicBoolean(false),
                killSignal = CompletableDeferred(),
                finished = CompletableDeferred(),
            )

        synchronized(slotLock) {
            when (val current = slot) {
                SessionSlot.Idle -> {
                    if (launcher.isBusyExternally()) {
                        throw McpConflictException("An interactive Freefall session is currently active. Stop it first.")
                    }
                    slot = SessionSlot.Running(ctx)
                }

                is SessionSlot.Running -> {
                    throw McpConflictException(
                        "Another Freefall MCP session (${current.ctx.sessionId}) is currently running in '${current.ctx.mode.wireName}' mode.",
                    )
                }

                is SessionSlot.PendingConfirmation -> {
                    throw McpConflictException(
                        "Freefall MCP session (${current.ctx.sessionId}) is waiting for confirmation ('${current.pending.title}'). Call /confirm or /stop first.",
                    )
                }
            }
        }

        clearRetainedInk()

        val policy =
            object : McpExecutionPolicy {
                override val mode: McpRunMode = request.mode
                override val autoConfirm: Boolean = request.autoConfirm

                override fun onReply(text: String) {
                    accumulator.addReply(text)
                }

                override fun onActionExecuted(record: McpActionRecord) {
                    accumulator.addAction(record)
                }

                override fun onInkChanged(hasInk: Boolean) {
                    accumulator.hasInk = hasInk
                }

                override suspend fun requestConfirmation(request: McpPendingConfirmation): Boolean {
                    val decision = CompletableDeferred<Boolean>()
                    confirmPrompts.trySend(ConfirmPromptEvent(request, decision))
                    return decision.await()
                }
            }

        val opened =
            try {
                launcher.openSession(request, policy)
            } catch (error: CancellationException) {
                releaseSlotIfMatches(ctx)
                throw error
            } catch (error: Exception) {
                releaseSlotIfMatches(ctx)
                return McpRunResponse(
                    status = "error",
                    sessionId = sessionId,
                    mode = request.mode,
                    reply = "",
                    actions = emptyList(),
                    pendingConfirmation = null,
                    durationMs = (clockMs() - startedAtMs).coerceAtLeast(0L),
                    error = error.message ?: error.javaClass.simpleName,
                )
            }

        ctx.opened = opened
        val agent =
            SkydiveAgent(
                session = opened.session,
                nanoTime = nanoTime,
                log = log,
                mcpPolicy = policy,
            )
        ctx.agent = agent

        if (ctx.stoppedByKillSwitch.get()) {
            teardownContext(ctx, preserveInk = false)
            return McpRunResponse(
                status = "stopped",
                sessionId = sessionId,
                mode = request.mode,
                reply = "",
                actions = emptyList(),
                pendingConfirmation = null,
                durationMs = (clockMs() - startedAtMs).coerceAtLeast(0L),
            )
        }

        ctx.agentTask =
            scope.async {
                runCatching {
                    agent.run(request.goal) {}
                }
            }

        return driveUntilOutcomeOrConfirm(ctx, request.timeoutSecs)
    }

    suspend fun confirm(request: McpConfirmRequest): McpRunResponse {
        val claimed =
            synchronized(slotLock) {
                when (val current = slot) {
                    is SessionSlot.PendingConfirmation -> {
                        if (current.ctx.sessionId != request.sessionId) {
                            throw McpConflictException(
                                "Session ID '${request.sessionId}' does not match pending confirmation session '${current.ctx.sessionId}'",
                            )
                        }
                        current.idleWatchdog.cancel()
                        slot = SessionSlot.Running(current.ctx)
                        current
                    }

                    is SessionSlot.Running -> {
                        throw McpConflictException(
                            "Session '${current.ctx.sessionId}' is currently running and not waiting for confirmation",
                        )
                    }

                    SessionSlot.Idle -> {
                        throw McpConflictException(
                            "No pending confirmation session found for '${request.sessionId}'",
                        )
                    }
                }
            }

        claimed.decision.complete(request.allow)
        return driveUntilOutcomeOrConfirm(claimed.ctx, request.timeoutSecs)
    }

    suspend fun stop(): McpStopResponse =
        stopMutex.withLock {
            var stoppedId: String? = null
            var clearedOverlay = false

            val action =
                synchronized(slotLock) {
                    when (val current = slot) {
                        SessionSlot.Idle -> {
                            null
                        }

                        is SessionSlot.Running -> {
                            current.ctx.stoppedByKillSwitch.set(true)
                            current.ctx.killSignal.complete(Unit)
                            current.ctx.agent?.cancel()
                            current
                        }

                        is SessionSlot.PendingConfirmation -> {
                            current.idleWatchdog.cancel()
                            current.ctx.stoppedByKillSwitch.set(true)
                            current.ctx.killSignal.complete(Unit)
                            current.decision.cancel()
                            slot = SessionSlot.Idle
                            current
                        }
                    }
                }

            when (action) {
                is SessionSlot.Running -> {
                    stoppedId = action.ctx.sessionId
                    withTimeoutOrNull(TEARDOWN_TIMEOUT_MS) {
                        action.ctx.finished.await()
                    }
                    clearedOverlay = true
                }

                is SessionSlot.PendingConfirmation -> {
                    stoppedId = action.ctx.sessionId
                    teardownContext(action.ctx, preserveInk = false)
                    clearedOverlay = true
                }

                SessionSlot.Idle, null -> {
                    Unit
                }
            }

            if (launcher.stopExternalSession()) {
                clearedOverlay = true
            }
            if (clearRetainedInk()) {
                clearedOverlay = true
            }
            McpStopResponse(
                status = "stopped",
                stoppedSessionId = stoppedId,
                clearedOverlay = clearedOverlay,
            )
        }

    private suspend fun driveUntilOutcomeOrConfirm(
        ctx: ActiveRunContext,
        timeoutSecs: Long,
    ): McpRunResponse {
        val task = checkNotNull(ctx.agentTask)
        val timeoutJob =
            scope.launch {
                delay(timeoutSecs * 1000L)
            }
        try {
            val event =
                select<DriveOutcome> {
                    ctx.killSignal.onAwait { DriveOutcome.Killed }
                    ctx.confirmPrompts.onReceive { prompt -> DriveOutcome.Confirm(prompt) }
                    task.onAwait { result -> DriveOutcome.Finished(result) }
                    timeoutJob.onJoin { DriveOutcome.TimedOut }
                }
            return when (event) {
                DriveOutcome.Killed -> {
                    teardownContext(ctx, preserveInk = false)
                    McpRunResponse(
                        status = "stopped",
                        sessionId = ctx.sessionId,
                        mode = ctx.mode,
                        reply = ctx.accumulator.replyText(null),
                        actions = ctx.accumulator.snapshotActions(),
                        pendingConfirmation = null,
                        durationMs = (clockMs() - ctx.startedAtMs).coerceAtLeast(0L),
                    )
                }

                DriveOutcome.TimedOut -> {
                    teardownContext(ctx, preserveInk = false)
                    McpRunResponse(
                        status = "timeout",
                        sessionId = ctx.sessionId,
                        mode = ctx.mode,
                        reply = ctx.accumulator.replyText(null),
                        actions = ctx.accumulator.snapshotActions(),
                        pendingConfirmation = null,
                        durationMs = (clockMs() - ctx.startedAtMs).coerceAtLeast(0L),
                        error = "Timed out after ${timeoutSecs}s",
                    )
                }

                is DriveOutcome.Confirm -> {
                    parkPendingConfirmation(ctx, event.prompt)
                    McpRunResponse(
                        status = "needs_confirmation",
                        sessionId = ctx.sessionId,
                        mode = ctx.mode,
                        reply = ctx.accumulator.replyText(null),
                        actions = ctx.accumulator.snapshotActions(),
                        pendingConfirmation = event.prompt.request,
                        durationMs = (clockMs() - ctx.startedAtMs).coerceAtLeast(0L),
                    )
                }

                is DriveOutcome.Finished -> {
                    finalizeCompleted(ctx, event.result)
                }
            }
        } catch (error: CancellationException) {
            withContext(NonCancellable) {
                teardownContext(ctx, preserveInk = false)
            }
            throw error
        } finally {
            timeoutJob.cancel()
        }
    }

    private sealed interface DriveOutcome {
        data object Killed : DriveOutcome

        data object TimedOut : DriveOutcome

        data class Confirm(
            val prompt: ConfirmPromptEvent,
        ) : DriveOutcome

        data class Finished(
            val result: Result<SessionResult>,
        ) : DriveOutcome
    }

    private suspend fun finalizeCompleted(
        ctx: ActiveRunContext,
        result: Result<SessionResult>,
    ): McpRunResponse {
        val wasKillSwitch = ctx.stoppedByKillSwitch.get()
        if (wasKillSwitch) {
            teardownContext(ctx, preserveInk = false)
            return McpRunResponse(
                status = "stopped",
                sessionId = ctx.sessionId,
                mode = ctx.mode,
                reply = ctx.accumulator.replyText(null),
                actions = ctx.accumulator.snapshotActions(),
                pendingConfirmation = null,
                durationMs = (clockMs() - ctx.startedAtMs).coerceAtLeast(0L),
            )
        }

        val sessionResult = result.getOrNull()
        val shouldKeepInk =
            sessionResult?.outcome == SessionOutcome.COMPLETED &&
                ctx.mode == McpRunMode.ANNOTATE &&
                ctx.accumulator.hasInk &&
                ctx.keepInkSecs > 0L

        val retainedHandle = teardownContext(ctx, preserveInk = shouldKeepInk)
        val inkKeptSecs =
            if (shouldKeepInk && retainedHandle != null) {
                installRetainedInk(retainedHandle, ctx.keepInkSecs)
                ctx.keepInkSecs
            } else {
                retainedHandle?.clear()
                null
            }

        val durationMs = (clockMs() - ctx.startedAtMs).coerceAtLeast(0L)
        if (sessionResult == null) {
            val err = result.exceptionOrNull()?.message ?: "Session failed"
            return McpRunResponse(
                status = "error",
                sessionId = ctx.sessionId,
                mode = ctx.mode,
                reply = ctx.accumulator.replyText(null),
                actions = ctx.accumulator.snapshotActions(),
                pendingConfirmation = null,
                durationMs = durationMs,
                error = err,
            )
        }

        return when (sessionResult.outcome) {
            SessionOutcome.COMPLETED -> {
                McpRunResponse(
                    status = "completed",
                    sessionId = ctx.sessionId,
                    mode = ctx.mode,
                    reply = ctx.accumulator.replyText(sessionResult.latestReply),
                    actions = ctx.accumulator.snapshotActions(),
                    pendingConfirmation = null,
                    durationMs = durationMs,
                    inkKeptSecs = inkKeptSecs,
                )
            }

            SessionOutcome.CANCELLED -> {
                McpRunResponse(
                    status = "stopped",
                    sessionId = ctx.sessionId,
                    mode = ctx.mode,
                    reply = ctx.accumulator.replyText(sessionResult.latestReply),
                    actions = ctx.accumulator.snapshotActions(),
                    pendingConfirmation = null,
                    durationMs = durationMs,
                )
            }

            SessionOutcome.FAILED, SessionOutcome.UNKNOWN -> {
                McpRunResponse(
                    status = "error",
                    sessionId = ctx.sessionId,
                    mode = ctx.mode,
                    reply = ctx.accumulator.replyText(sessionResult.latestReply),
                    actions = ctx.accumulator.snapshotActions(),
                    pendingConfirmation = null,
                    durationMs = durationMs,
                    error = sessionResult.summary,
                )
            }
        }
    }

    private fun parkPendingConfirmation(
        ctx: ActiveRunContext,
        prompt: ConfirmPromptEvent,
    ) {
        val watchdog =
            scope.launch {
                delay(confirmIdleTimeoutMs)
                expirePendingConfirmation(ctx.sessionId)
            }
        synchronized(slotLock) {
            slot =
                SessionSlot.PendingConfirmation(
                    ctx = ctx,
                    pending = prompt.request,
                    decision = prompt.decision,
                    idleWatchdog = watchdog,
                )
        }
    }

    private suspend fun expirePendingConfirmation(expectedSessionId: String) {
        val expired =
            synchronized(slotLock) {
                val current = slot as? SessionSlot.PendingConfirmation
                if (current != null && current.ctx.sessionId == expectedSessionId) {
                    slot = SessionSlot.Idle
                    current
                } else {
                    null
                }
            } ?: return
        log(LogLevel.INFO, "MCP pending confirmation timed out for ${expired.ctx.sessionId}")
        expired.decision.cancel()
        teardownContext(expired.ctx, preserveInk = false)
    }

    private suspend fun teardownContext(
        ctx: ActiveRunContext,
        preserveInk: Boolean,
    ): RetainedOverlayHandle? {
        var retained: RetainedOverlayHandle? = null
        if (preserveInk) {
            retained = runCatching { ctx.opened?.retainInk?.invoke() }.getOrNull()
        }
        ctx.agent?.cancel()
        ctx.agentTask?.let { task ->
            if (!task.isCompleted) {
                withTimeoutOrNull(TEARDOWN_TIMEOUT_MS) {
                    runCatching { task.await() }
                } ?: task.cancel()
            }
        }
        if (ctx.agentTask == null) {
            runCatching { ctx.opened?.session?.close() }
        }
        runCatching { ctx.opened?.onClosed?.invoke() }
        ctx.confirmPrompts.close()
        releaseSlotIfMatches(ctx)
        return retained
    }

    private fun releaseSlotIfMatches(ctx: ActiveRunContext) {
        synchronized(slotLock) {
            val current = slot
            if ((current is SessionSlot.Running && current.ctx === ctx) ||
                (current is SessionSlot.PendingConfirmation && current.ctx === ctx)
            ) {
                slot = SessionSlot.Idle
            }
        }
        ctx.finished.complete(Unit)
    }

    private fun installRetainedInk(
        handle: RetainedOverlayHandle,
        ttlSecs: Long,
    ) {
        val generation = inkGeneration.incrementAndGet()
        val expiresAtMs = clockMs() + ttlSecs * 1000L
        val timerJob =
            scope.launch {
                delay(ttlSecs * 1000L)
                dropRetainedInkIfGeneration(generation)
            }
        val previous =
            synchronized(inkLock) {
                val old = retainedInk
                retainedInk = RetainedInkSlot(generation, handle, expiresAtMs, timerJob)
                old
            }
        previous?.let {
            it.timerJob.cancel()
            runCatching { it.handle.clear() }
        }
    }

    private fun dropRetainedInkIfGeneration(generation: Long) {
        val taken =
            synchronized(inkLock) {
                if (retainedInk?.generation == generation) {
                    val old = retainedInk
                    retainedInk = null
                    old
                } else {
                    null
                }
            }
        taken?.let {
            it.timerJob.cancel()
            runCatching { it.handle.clear() }
        }
    }

    fun clearRetainedInk(): Boolean {
        val taken =
            synchronized(inkLock) {
                val old = retainedInk
                retainedInk = null
                old
            }
        if (taken == null) return false
        taken.timerJob.cancel()
        runCatching { taken.handle.clear() }
        return true
    }

    private companion object {
        const val TEARDOWN_TIMEOUT_MS = 5_000L
    }
}
