package io.github.colonelpanic8.freefall.mcp

import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.booleanOrNull
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.longOrNull
import kotlinx.serialization.json.put

const val DEFAULT_MCP_PORT = 18765
const val DEFAULT_MCP_TIMEOUT_SECS = 90L
const val MIN_MCP_TIMEOUT_SECS = 5L
const val MAX_MCP_TIMEOUT_SECS = 300L
const val DEFAULT_ANNOTATE_KEEP_INK_SECS = 15L
const val MAX_MCP_KEEP_INK_SECS = 300L
const val DEFAULT_CONFIRM_IDLE_TIMEOUT_MS = 120_000L
const val MAX_MCP_GOAL_BYTES = 16 * 1024
const val MAX_MCP_REQUEST_BODY_BYTES = 64 * 1024

enum class McpRunMode(
    val wireName: String,
) {
    INSPECT("inspect"),
    ANNOTATE("annotate"),
    OPERATE("operate"),
    ;

    companion object {
        fun fromWire(raw: String): McpRunMode? =
            when (raw.trim().lowercase()) {
                "inspect" -> INSPECT
                "annotate" -> ANNOTATE
                "operate" -> OPERATE
                else -> null
            }
    }
}

sealed interface McpCommandDecision {
    data object Execute : McpCommandDecision

    data object CaptureReplyOnly : McpCommandDecision

    data class Deny(
        val reason: String,
    ) : McpCommandDecision
}

fun evaluateMcpCommandPolicy(
    mode: McpRunMode,
    commandType: String,
    drawing: Boolean,
    reply: Boolean,
    hasOverlay: Boolean,
): McpCommandDecision {
    if (commandType in ALWAYS_ALLOWED_COMMANDS) {
        return McpCommandDecision.Execute
    }
    if (commandType == "computer.confirm") {
        return when (mode) {
            McpRunMode.INSPECT -> {
                McpCommandDecision.Deny("Blocked by MCP inspect mode: device operations are disabled")
            }

            McpRunMode.ANNOTATE -> {
                McpCommandDecision.Deny("Blocked by MCP annotate mode: device operations are disabled")
            }

            McpRunMode.OPERATE -> {
                McpCommandDecision.Execute
            }
        }
    }
    if (drawing) {
        return when (mode) {
            McpRunMode.INSPECT -> {
                if (reply) {
                    McpCommandDecision.CaptureReplyOnly
                } else {
                    McpCommandDecision.Deny("Blocked by MCP inspect mode: screen annotation is disabled")
                }
            }

            McpRunMode.ANNOTATE, McpRunMode.OPERATE -> {
                if (reply && !hasOverlay) {
                    McpCommandDecision.CaptureReplyOnly
                } else {
                    McpCommandDecision.Execute
                }
            }
        }
    }
    return when (mode) {
        McpRunMode.INSPECT -> {
            McpCommandDecision.Deny("Blocked by MCP inspect mode: device input is disabled")
        }

        McpRunMode.ANNOTATE -> {
            McpCommandDecision.Deny("Blocked by MCP annotate mode: touch and keyboard input are disabled")
        }

        McpRunMode.OPERATE -> {
            McpCommandDecision.Execute
        }
    }
}

private val ALWAYS_ALLOWED_COMMANDS =
    setOf(
        "computer.stop",
        "computer.hangup",
        "computer.release",
        "computer.wait",
        "computer.sleep",
        "computer.inspect",
        "computer.confirm.cancel",
    )

class McpBadRequestException(
    message: String,
) : IllegalArgumentException(message)

class McpConflictException(
    message: String,
) : IllegalStateException(message)

data class McpRunRequest(
    val goal: String,
    val mode: McpRunMode = McpRunMode.INSPECT,
    val timeoutSecs: Long = DEFAULT_MCP_TIMEOUT_SECS,
    val autoConfirm: Boolean = false,
    val keepInkSecs: Long = if (mode == McpRunMode.ANNOTATE) DEFAULT_ANNOTATE_KEEP_INK_SECS else 0L,
)

data class McpConfirmRequest(
    val sessionId: String,
    val allow: Boolean,
    val timeoutSecs: Long = DEFAULT_MCP_TIMEOUT_SECS,
)

data class McpActionRecord(
    val commandType: String,
    val summary: String,
    val succeeded: Boolean,
    val error: String? = null,
    val durationMs: Long = 0L,
) {
    fun toJson(): JsonObject =
        buildJsonObject {
            put("command_type", commandType)
            put("summary", summary)
            put("succeeded", succeeded)
            if (error != null) put("error", error)
            put("duration_ms", durationMs)
        }
}

data class McpPendingConfirmation(
    val commandId: String,
    val title: String,
    val detail: String? = null,
) {
    fun toJson(): JsonObject =
        buildJsonObject {
            put("command_id", commandId)
            put("title", title)
            if (detail != null) put("detail", detail)
        }
}

data class McpRunResponse(
    val status: String,
    val sessionId: String,
    val mode: McpRunMode,
    val reply: String,
    val actions: List<McpActionRecord>,
    val pendingConfirmation: McpPendingConfirmation?,
    val durationMs: Long,
    val inkKeptSecs: Long? = null,
    val error: String? = null,
) {
    fun toJson(): JsonObject =
        buildJsonObject {
            put("status", status)
            put("session_id", sessionId)
            put("mode", mode.wireName)
            put("reply", reply)
            put("actions", JsonArray(actions.map { it.toJson() }))
            put("pending_confirmation", pendingConfirmation?.toJson() ?: JsonNull)
            put("duration_ms", durationMs)
            if (inkKeptSecs != null) put("ink_kept_secs", inkKeptSecs)
            if (error != null) put("error", error)
        }
}

data class McpStopResponse(
    val status: String = "stopped",
    val stoppedSessionId: String? = null,
    val clearedOverlay: Boolean = false,
) {
    fun toJson(): JsonObject =
        buildJsonObject {
            put("status", status)
            if (stoppedSessionId != null) put("stopped_session_id", stoppedSessionId) else put("stopped_session_id", JsonNull)
            put("cleared_overlay", clearedOverlay)
        }
}

data class McpActiveSessionStatus(
    val sessionId: String,
    val mode: McpRunMode,
    val state: String,
    val elapsedMs: Long,
    val pendingConfirmation: McpPendingConfirmation? = null,
) {
    fun toJson(): JsonObject =
        buildJsonObject {
            put("session_id", sessionId)
            put("mode", mode.wireName)
            put("state", state)
            put("elapsed_ms", elapsedMs)
            put("pending_confirmation", pendingConfirmation?.toJson() ?: JsonNull)
        }
}

data class McpHostInfo(
    val version: String,
    val signedIn: Boolean,
    val screenControlReady: Boolean,
    val activeRoute: String?,
    val overlayGranted: Boolean,
    val device: String,
    val androidSdk: Int,
)

data class McpStatusSnapshot(
    val version: String,
    val state: String,
    val signedIn: Boolean,
    val screenControlReady: Boolean,
    val activeRoute: String?,
    val overlayGranted: Boolean,
    val device: String,
    val androidSdk: Int,
    val bindAddress: String,
    val port: Int,
    val authRequired: Boolean,
    val activeSession: McpActiveSessionStatus?,
    val retainedInkRemainingSecs: Long?,
) {
    fun toJson(): JsonObject =
        buildJsonObject {
            put("version", version)
            put("state", state)
            put("signed_in", signedIn)
            put("screen_control_ready", screenControlReady)
            if (activeRoute != null) put("active_route", activeRoute) else put("active_route", JsonNull)
            put("overlay_granted", overlayGranted)
            put("device", device)
            put("android_sdk", androidSdk)
            put("bind_address", bindAddress)
            put("port", port)
            put("auth_required", authRequired)
            put("active_session", activeSession?.toJson() ?: JsonNull)
            if (retainedInkRemainingSecs != null) {
                put("retained_ink_remaining_secs", retainedInkRemainingSecs)
            } else {
                put("retained_ink_remaining_secs", JsonNull)
            }
        }
}

fun parseMcpRunRequest(body: JsonObject): McpRunRequest {
    val goalEl = body["goal"]
    val goal =
        (goalEl as? JsonPrimitive)
            ?.takeIf { it.isString }
            ?.content
            ?.trim()
            ?.takeIf { it.isNotEmpty() }
            ?: throw McpBadRequestException("Missing required non-empty string parameter 'goal'")
    if (goal.toByteArray(Charsets.UTF_8).size > MAX_MCP_GOAL_BYTES) {
        throw McpBadRequestException("Parameter 'goal' exceeds maximum size of $MAX_MCP_GOAL_BYTES bytes")
    }
    val mode =
        when (val rawMode = body["mode"]) {
            null, JsonNull -> {
                McpRunMode.INSPECT
            }

            is JsonPrimitive -> {
                if (!rawMode.isString) throw McpBadRequestException("Parameter 'mode' must be a string")
                McpRunMode.fromWire(rawMode.content)
                    ?: throw McpBadRequestException(
                        "Invalid mode '${rawMode.content.trim()}': expected one of 'inspect', 'annotate', 'operate'",
                    )
            }

            else -> {
                throw McpBadRequestException("Parameter 'mode' must be a string")
            }
        }
    val timeoutSecs = parseTimeoutSecs(body["timeout_secs"])
    val autoConfirm =
        when (val rawAuto = body["auto_confirm"]) {
            null, JsonNull -> {
                false
            }

            is JsonPrimitive -> {
                if (rawAuto.isString) throw McpBadRequestException("Parameter 'auto_confirm' must be a boolean")
                rawAuto.booleanOrNull ?: throw McpBadRequestException("Parameter 'auto_confirm' must be a boolean")
            }

            else -> {
                throw McpBadRequestException("Parameter 'auto_confirm' must be a boolean")
            }
        }
    val defaultKeepInk = if (mode == McpRunMode.ANNOTATE) DEFAULT_ANNOTATE_KEEP_INK_SECS else 0L
    val keepInkSecs =
        when (val rawKeep = body["keep_ink_secs"]) {
            null, JsonNull -> {
                defaultKeepInk
            }

            is JsonPrimitive -> {
                if (rawKeep.isString) throw McpBadRequestException("Parameter 'keep_ink_secs' must be a non-negative integer")
                val parsed =
                    rawKeep.longOrNull?.takeIf { rawKeep.content.all(Char::isDigit) }
                        ?: throw McpBadRequestException("Parameter 'keep_ink_secs' must be a non-negative integer")
                if (parsed !in 0L..MAX_MCP_KEEP_INK_SECS) {
                    throw McpBadRequestException("Parameter 'keep_ink_secs' must be at most $MAX_MCP_KEEP_INK_SECS")
                }
                parsed
            }

            else -> {
                throw McpBadRequestException("Parameter 'keep_ink_secs' must be a non-negative integer")
            }
        }
    return McpRunRequest(
        goal = goal,
        mode = mode,
        timeoutSecs = timeoutSecs,
        autoConfirm = autoConfirm,
        keepInkSecs = keepInkSecs,
    )
}

fun parseMcpConfirmRequest(body: JsonObject): McpConfirmRequest {
    val sessionId =
        (body["session_id"] as? JsonPrimitive)
            ?.takeIf { it.isString }
            ?.content
            ?.trim()
            ?.takeIf { it.isNotEmpty() }
            ?: throw McpBadRequestException("Missing required non-empty string parameter 'session_id'")
    val rawAllow = body["allow"]
    val allow =
        (rawAllow as? JsonPrimitive)?.takeIf { !it.isString }?.booleanOrNull
            ?: throw McpBadRequestException("Missing required boolean parameter 'allow'")
    val timeoutSecs = parseTimeoutSecs(body["timeout_secs"])
    return McpConfirmRequest(
        sessionId = sessionId,
        allow = allow,
        timeoutSecs = timeoutSecs,
    )
}

private fun parseTimeoutSecs(element: kotlinx.serialization.json.JsonElement?): Long =
    when (element) {
        null, JsonNull -> {
            DEFAULT_MCP_TIMEOUT_SECS
        }

        is JsonPrimitive -> {
            if (element.isString) throw McpBadRequestException("Parameter 'timeout_secs' must be a positive integer")
            val parsed =
                element.longOrNull?.takeIf { element.content.all(Char::isDigit) }
                    ?: throw McpBadRequestException("Parameter 'timeout_secs' must be a positive integer")
            if (parsed !in MIN_MCP_TIMEOUT_SECS..MAX_MCP_TIMEOUT_SECS) {
                throw McpBadRequestException(
                    "Parameter 'timeout_secs' must be between $MIN_MCP_TIMEOUT_SECS and $MAX_MCP_TIMEOUT_SECS",
                )
            }
            parsed
        }

        else -> {
            throw McpBadRequestException("Parameter 'timeout_secs' must be a positive integer")
        }
    }
