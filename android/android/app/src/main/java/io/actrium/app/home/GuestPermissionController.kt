package io.actrium.app.home

import android.app.Activity
import android.os.Handler
import android.os.Looper
import androidx.appcompat.app.AlertDialog
import io.actrium.app.renderer.KeelCapabilityRequest
import io.actrium.app.renderer.KeelCapabilityResult
import org.json.JSONObject

/** Native, per-call capability authorization scoped to the verified app and tab. */
class GuestPermissionController(
    private val activity: Activity,
    private val isFrontRevisionCurrent: (tabId: String, frontRevision: String) -> Boolean,
) {
    private data class PendingAuthorization(
        val request: KeelCapabilityRequest,
        val capability: String,
        val completion: (KeelCapabilityResult) -> Unit,
    )

    private val mainHandler = Handler(Looper.getMainLooper())
    private val preferences = activity.getSharedPreferences(PREFS_NAME, Activity.MODE_PRIVATE)
    private val sessionGrants = mutableSetOf<String>()
    private val sessionDenials = mutableSetOf<String>()
    private val queue = ArrayDeque<PendingAuthorization>()
    private var activeAuthorization: PendingAuthorization? = null
    private var activeDialog: AlertDialog? = null
    private var disposed = false

    fun authorize(
        request: KeelCapabilityRequest,
        capability: String,
        completion: (KeelCapabilityResult) -> Unit,
    ) {
        mainHandler.post {
            if (disposed) {
                completion(KeelCapabilityResult.failure("The browser closed"))
                return@post
            }
            if (!isFrontRevisionCurrent(request.tabId, request.frontRevision)) {
                completion(KeelCapabilityResult.failure(INACTIVE_FRONT_ERROR))
                return@post
            }
            if (!declaredBy(request, capability) || capability !in SUPPORTED_CAPABILITIES) {
                completion(KeelCapabilityResult.failure("Capability is not declared: $capability"))
                return@post
            }
            if (capability !in USER_GRANT_CAPABILITIES || hasGrant(request, capability)) {
                completion(KeelCapabilityResult.success())
                return@post
            }
            if (sessionKey(request, capability) in sessionDenials) {
                completion(KeelCapabilityResult.failure("Permission denied: $capability"))
                return@post
            }
            queue.add(PendingAuthorization(request, capability, completion))
            presentNext()
        }
    }

    fun clearTab(tabId: String) {
        mainHandler.post {
            sessionGrants.removeAll { it.startsWith("$tabId|") }
            sessionDenials.removeAll { it.startsWith("$tabId|") }
            activeAuthorization?.takeIf { it.request.tabId == tabId }?.let { active ->
                activeAuthorization = null
                activeDialog?.setOnCancelListener(null)
                activeDialog?.dismiss()
                activeDialog = null
                active.completion(KeelCapabilityResult.failure("The guest tab closed"))
            }
            val remaining = ArrayDeque<PendingAuthorization>()
            while (queue.isNotEmpty()) {
                val pending = queue.removeFirst()
                if (pending.request.tabId == tabId) {
                    pending.completion(KeelCapabilityResult.failure("The guest tab closed"))
                } else {
                    remaining.add(pending)
                }
            }
            queue.addAll(remaining)
            presentNext()
        }
    }

    fun dispose() {
        disposed = true
        val active = activeAuthorization
        activeAuthorization = null
        activeDialog?.setOnCancelListener(null)
        activeDialog?.dismiss()
        activeDialog = null
        active?.completion?.invoke(KeelCapabilityResult.failure("The browser closed"))
        while (queue.isNotEmpty()) {
            queue.removeFirst().completion(KeelCapabilityResult.failure("The browser closed"))
        }
    }

    private fun declaredBy(request: KeelCapabilityRequest, capability: String): Boolean {
        val profile = request.profileJson?.let { runCatching { JSONObject(it) }.getOrNull() }
        val permissions = profile?.optJSONArray("permissions") ?: return false
        return (0 until permissions.length()).any { declares(permissions.optString(it), capability) }
    }

    fun hasActiveGrant(request: KeelCapabilityRequest, capability: String): Boolean =
        !disposed && isFrontRevisionCurrent(request.tabId, request.frontRevision) &&
            declaredBy(request, capability) && hasGrant(request, capability)

    private fun hasGrant(request: KeelCapabilityRequest, capability: String): Boolean {
        if (sessionKey(request, capability) in sessionGrants) return true
        val grants = preferences.getStringSet(persistentKey(request, capability), emptySet()).orEmpty()
        return GRANTED in grants
    }

    private fun presentNext() {
        if (activeDialog != null || queue.isEmpty() || disposed) return
        val pending = queue.removeFirst()
        if (!isFrontRevisionCurrent(pending.request.tabId, pending.request.frontRevision)) {
            pending.completion(KeelCapabilityResult.failure(INACTIVE_FRONT_ERROR))
            presentNext()
            return
        }
        activeAuthorization = pending
        val profile = pending.request.profileJson?.let { runCatching { JSONObject(it) }.getOrNull() }
        val appName = profile?.optString("displayName")?.takeIf { it.isNotBlank() }
            ?: pending.request.fingerprint
        fun settle(grant: Grant) {
            if (activeAuthorization !== pending) return
            activeAuthorization = null
            activeDialog = null
            if (!isFrontRevisionCurrent(pending.request.tabId, pending.request.frontRevision)) {
                pending.completion(KeelCapabilityResult.failure(INACTIVE_FRONT_ERROR))
                presentNext()
                return
            }
            when (grant) {
                Grant.SESSION -> {
                    sessionGrants += sessionKey(pending.request, pending.capability)
                    pending.completion(KeelCapabilityResult.success())
                }
                Grant.PERSISTENT -> {
                    sessionGrants += sessionKey(pending.request, pending.capability)
                    val key = persistentKey(pending.request, pending.capability)
                    preferences.edit().putStringSet(key, setOf(GRANTED)).apply()
                    pending.completion(KeelCapabilityResult.success())
                }
                Grant.DENIED -> {
                    sessionDenials += sessionKey(pending.request, pending.capability)
                    pending.completion(
                        KeelCapabilityResult.failure("Permission denied: ${pending.capability}"),
                    )
                }
            }
            presentNext()
        }
        val dialog = AlertDialog.Builder(activity)
            .setTitle("Permission Request")
            .setMessage("$appName requests ${pending.capability}.")
            .setPositiveButton("Always Allow") { _, _ -> settle(Grant.PERSISTENT) }
            .setNegativeButton("Deny") { _, _ -> settle(Grant.DENIED) }
            .setNeutralButton("Allow for This Session") { _, _ -> settle(Grant.SESSION) }
            .setOnCancelListener { settle(Grant.DENIED) }
            .create()
        activeDialog = dialog
        try {
            dialog.show()
        } catch (e: Exception) {
            activeAuthorization = null
            activeDialog = null
            pending.completion(
                KeelCapabilityResult.failure(e.message ?: "Could not present the permission request"),
            )
            presentNext()
        }
    }

    private fun sessionKey(request: KeelCapabilityRequest, capability: String) =
        "${request.tabId}|$capability"

    private fun persistentKey(request: KeelCapabilityRequest, capability: String): String {
        val profile = request.profileJson?.let { runCatching { JSONObject(it) }.getOrNull() }
        val appId = profile?.optString("frontType") ?: request.fingerprint
        return "${request.fingerprint}|$appId|$capability"
    }

    private fun declares(declaration: String, capability: String): Boolean {
        if (declaration == capability) return true
        if (capability == "service.call" && declaration == "host:service.call") return true
        if (capability == "service.on" && declaration == "host:service.on") return true
        if (capability == "host:clipboard.write" && declaration == "host:clipboard.writeText") return true
        // A module declaration grants its implemented methods, matching the
        // shared capability-name expansion used by macOS.
        val module = capability.substringBeforeLast('.', "")
        return declaration == module || declaration == module.removePrefix("host:")
    }

    private enum class Grant { SESSION, PERSISTENT, DENIED }

    companion object {
        private const val PREFS_NAME = "keel-capability-grants"
        private const val GRANTED = "granted"
        private const val INACTIVE_FRONT_ERROR = "The Front is no longer active"

        private val USER_GRANT_CAPABILITIES = setOf(
            "host:clipboard.write",
            "host:speech.recognize",
            "host:tts.speak",
            "host:file-import.pick",
            "host:file-export.save",
        )
        private val SUPPORTED_CAPABILITIES = setOf(
            "service.call",
            "service.on",
            "host:service-stream.register",
            "host:service-stream.unregister",
            "host:service-stream.onChunk",
            "host:service-stream.send",
            "host:service-stream.closeUpload",
            "host:clipboard.write",
            "host:tab.setTitle",
            "host:tab.setActiveTopology",
            "host:local-storage.getItem",
            "host:local-storage.setItem",
            "host:local-storage.removeItem",
            "host:local-storage.replaceItems",
            "host:speech.recognize",
            "host:speech.stop",
            "host:tts.speak",
            "host:tts.stop",
            "host:file-import.pick",
            "host:file-import.read",
            "host:file-import.thumbnail",
            "host:file-import.openPreview",
            "host:file-import.release",
            "host:file-import.read",
            "host:file-import.thumbnail",
            "host:file-export.save",
        )
    }
}
