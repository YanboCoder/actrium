package io.actrium.app.renderer

import android.app.Service
import android.content.ComponentCallbacks
import android.content.Context
import android.content.Intent
import android.content.res.Configuration
import android.graphics.Color
import android.hardware.display.DisplayManager
import android.os.Bundle
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.os.Process
import android.os.SystemClock
import android.view.Display
import android.view.SurfaceControlViewHost
import android.widget.FrameLayout
import com.facebook.react.ReactApplication
import com.facebook.react.ReactRootView
import io.actrium.app.BuildConfig
import io.actrium.app.core.log.AppLog
import org.json.JSONObject
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference
import java.util.zip.ZipFile

/**
 * Runs in a dedicated `:rendererN` process. Hosts one or more tabs of the
 * SAME fingerprint (publisher domain); different fingerprints never share a
 * process (site isolation, mirroring the macOS RendererProcessPool).
 *
 * Each tab's view is embedded into the host through SurfaceControlViewHost:
 * the renderer sets the root view, hands out a SurfacePackage, and the host
 * attaches it to its SurfaceView. Input is dispatched by the system according
 * to the SurfaceControl's on-screen placement.
 *
 * The root view is a ReactRootView running the ActriumGuestHost component;
 * the verified guest bundle arrives via loadPackage and is served to JS by
 * [RendererGuestModule].
 */
open class RendererService : Service() {

    private val mainHandler = Handler(Looper.getMainLooper())
    private val tabs = ConcurrentHashMap<String, TabSurface>()
    private val stagedPackages = ConcurrentHashMap<PackageKey, StagedPackage>()
    private val committedCandidates = ConcurrentHashMap<PackageKey, CommittedCandidate>()
    private val surfaceRecovery = EmbeddedSurfaceRecovery(
        post = { block -> mainHandler.post { block() } },
        postDelayed = { block, delayMs -> mainHandler.postDelayed({ block() }, delayMs) },
        currentTab = { tabs[it] },
    )

    /** Trailing-edge debounce for tap-triggered presentation; a burst of taps
     *  on one tab presents the last commit instead of a stale one. */
    private val tapPresentation = TapPresentation(
        postDelayed = { call, delayMs -> mainHandler.postDelayed(call, delayMs) },
        removeCallbacks = { call -> mainHandler.removeCallbacks(call) },
        present = { tabId -> surfaceRecovery.forceFrame(tabId) },
    )

    /** A renderer process has no Activity, so RN's Activity-driven
     *  `onConfigurationChanged` never reaches the Appearance module: JS
     *  `useColorScheme()` would stay at the launch scheme, and a Guest's
     *  "Follow System" theme would keep that stale value until relaunch.
     *  Forward system configuration changes to the React instance instead. */
    private val configurationCallbacks = object : ComponentCallbacks {
        override fun onConfigurationChanged(newConfig: Configuration) {
            val reactHost = (application as? ReactApplication)?.reactNativeHost ?: return
            if (!reactHost.hasInstance()) return
            mainHandler.post {
                reactHost.reactInstanceManager.onConfigurationChanged(application, newConfig)
            }
        }

        override fun onLowMemory() = Unit
    }

    @Volatile
    private var host: IRendererHost? = null

    private data class PackageKey(val tabId: String, val attachmentId: String)

    private data class StagedPackage(
        val frontRevision: String,
        val code: String,
        val profileJson: String,
    )

    /** A committed replacement mounted in its own root view, waiting for the
     *  Host to validate the attachment before it becomes visible. */
    private data class CommittedCandidate(
        val view: ReactRootView,
        val frontRevision: String,
        val mountedAtMs: Long,
    )

    private class TabSurface(
        val scvh: SurfaceControlViewHost,
        /** Stable root installed into the SCVH; committed Guests swap in as
         *  its child because ViewRootImpl installs an SCVH root only once. */
        val container: FrameLayout,
        var view: ReactRootView?,
        val hostToken: IBinder?,
        override var width: Int,
        override var height: Int,
        var displayedRevision: String?,
        /** A real re-configuration is still owed before frames reach the
         *  screen. Set on attach and on surface recreation. Main thread only. */
        override var needsReconfigure: Boolean = false,
        /** A bounded fallback recovery is armed; cleared when it runs. */
        override var deadlineScheduled: Boolean = false,
        /** Monotonic per-recovery marker; stale deadlines are dropped. Read
         *  from the settle path off the main thread, so it is volatile. */
        @Volatile
        override var recoveryGeneration: Int = 0,
    ) : ReconfigurableSurface {
        override fun relayout(width: Int, height: Int) = scvh.relayout(width, height)

        override fun requestLayout() {
            view?.requestLayout()
        }
    }

    private val binder = object : IRendererService.Stub() {
        override fun attachTab(
            tabId: String,
            hostToken: IBinder?,
            width: Int,
            height: Int,
            config: Bundle?,
        ): Bundle = runOnMainAndWait {
            config?.getString("frontRevision")?.takeIf { it.isNotEmpty() }
                ?: error("The Front revision is missing")
            val existing = tabs[tabId]
            if (existing != null) RendererGuestMenus.dismiss(tabId)
            if (existing != null && existing.hostToken == hostToken) {
                existing.width = width
                existing.height = height
                existing.scvh.relayout(width, height)
                existing.width = width
                existing.height = height
                return@runOnMainAndWait Bundle().apply {
                    putParcelable(KEY_SURFACE_PACKAGE, existing.scvh.surfacePackage)
                }
            }
            // A recreated host Activity supplies a new input token. Release
            // only the old surface host; detach any displayed Guest from its
            // old container so the same running root moves to the new host.
            // A brand-new tab has no root yet: starting one here would let it
            // pull the committed bundle concurrently with the candidate root.
            val display = getSystemService(DisplayManager::class.java)
                .getDisplay(Display.DEFAULT_DISPLAY)
            val displayContext = createDisplayContext(display)
            val view = existing?.view
            if (view != null) existing?.container?.removeView(view)
            existing?.scvh?.release()
            val container = GuestSurfaceContainer.create(displayContext, view) {
                tapPresentation.request(tabId)
            }
            val scvh = SurfaceControlViewHost(displayContext, display, hostToken)
            // ViewRootImpl installs a SurfaceControlViewHost root only once.
            // Keep this container stable and swap its child on adoption.
            scvh.setView(container, width, height)
            val tab = TabSurface(
                scvh = scvh,
                container = container,
                view = view,
                hostToken = hostToken,
                width = width,
                height = height,
                displayedRevision = existing?.displayedRevision,
            )
            tabs[tabId] = tab
            AppLog.i(TAG) { "attachTab $tabId in pid=${Process.myPid()} (${config?.getString("fingerprint")})" }
            // The first attach can race the host surface and drop the Guest's
            // first frames; mark it so the settle/deadline reconfigures once.
            surfaceRecovery.markNeedsReconfigure(tabId)
            Bundle().apply { putParcelable(KEY_SURFACE_PACKAGE, scvh.surfacePackage) }
        }

        override fun loadPackage(
            tabId: String,
            packageFd: ParcelFileDescriptor?,
            profileJson: String?,
            frontRevision: String?,
            attachmentId: String?,
        ): String? {
            packageFd ?: return "The Guest package descriptor is missing"
            val key = PackageKey(tabId, attachmentId.orEmpty())
            return try {
                val revision = frontRevision?.takeIf { it.isNotEmpty() }
                    ?: error("The Front revision is missing")
                require(!attachmentId.isNullOrEmpty()) { "The renderer attachment ID is missing" }
                val bytes = ParcelFileDescriptor.AutoCloseInputStream(packageFd).use { it.readBytes() }
                val code = extractGuestBundle(bytes, profileJson)
                stagedPackages[key] = StagedPackage(revision, code, profileJson ?: "{}")
                AppLog.i(TAG) { "guest bundle staged for $tabId: ${code.length} chars (pid=${Process.myPid()})" }
                null
            } catch (e: Exception) {
                stagedPackages.remove(key)
                AppLog.e(TAG, e) { "failed to load package for $tabId" }
                e.message ?: "Failed to load the guest package"
            }
        }

        override fun stageSystemPage(
            tabId: String,
            profileJson: String?,
            frontRevision: String?,
            attachmentId: String?,
        ): String? {
            val key = PackageKey(tabId, attachmentId.orEmpty())
            return try {
                val revision = frontRevision?.takeIf { it.isNotEmpty() }
                    ?: error("The Front revision is missing")
                require(!attachmentId.isNullOrEmpty()) { "The renderer attachment ID is missing" }
                val profile = JSONObject(profileJson ?: "{}")
                require(profile.has("systemAppType")) { "The system page type is missing" }
                stagedPackages[key] = StagedPackage(revision, "", profile.toString())
                null
            } catch (e: Exception) {
                stagedPackages.remove(key)
                e.message ?: "Failed to stage the system page"
            }
        }

        override fun commitPackage(tabId: String, attachmentId: String?, callback: IRendererCommitCallback?) {
            // Asynchronous: the host must never block on this commit. The
            // reply goes back through [callback] once the renderer main
            // thread has mounted (or rejected) the staged package.
            mainHandler.post {
                val error = commitStagedPackage(tabId, attachmentId)
                // The Host may disconnect before the reply arrives; a failed
                // delivery must never crash the renderer main thread.
                runCatching { callback?.onCommitComplete(error) }
                    .onFailure { AppLog.w(TAG, it) { "failed to deliver commit reply for $tabId" } }
            }
        }

        /** Returns null when the staged package was committed, or the error. */
        private fun commitStagedPackage(tabId: String, attachmentId: String?): String? {
            val key = PackageKey(tabId, attachmentId.orEmpty())
            val staged = stagedPackages.remove(key)
                ?: return "The staged Guest package is no longer available"
            val tab = tabs[tabId]
                ?: return "The Guest renderer tab is no longer available"
            return try {
                RendererGuestHolder.setGuestCode(tabId, staged.frontRevision, staged.code, staged.profileJson)
                sweepStaleCommittedCandidates(tabId)
                // Mount the candidate in its own root so a superseded commit
                // leaves the displayed Guest untouched. The Host adopts the
                // candidate only after it validates the attachment.
                val candidate = buildGuestView(displayContext(), tabId, staged.frontRevision)
                committedCandidates[key] = CommittedCandidate(
                    candidate,
                    staged.frontRevision,
                    SystemClock.elapsedRealtime(),
                )
                retainLiveGuestRevisions(tabId)
                // Guarantee reclamation even if the tab goes idle: the host
                // may already have abandoned this commit (its watchdog), in
                // which case no further activity would ever trigger the
                // sweep, and this root would leak until the tab closes.
                mainHandler.postDelayed(
                    { sweepStaleCommittedCandidates(tabId) },
                    STALE_CANDIDATE_TTL_MS,
                )
                AppLog.i(TAG) { "guest bundle committed for $tabId (pid=${Process.myPid()})" }
                null
            } catch (e: Exception) {
                committedCandidates.remove(key)?.let(::releaseCommittedCandidate)
                retainLiveGuestRevisions(tabId)
                AppLog.e(TAG, e) { "failed to commit package for $tabId" }
                e.message ?: "Failed to commit the guest package"
            }
        }

        override fun adoptCommittedPackage(
            tabId: String,
            attachmentId: String?,
            callback: IRendererAdoptionCallback?,
        ) {
            // The Host keeps the previous owner until this attachment-scoped
            // reply confirms that the candidate is actually displayed.
            mainHandler.post {
                val error = try {
                    sweepStaleCommittedCandidates(tabId)
                    val key = PackageKey(tabId, attachmentId.orEmpty())
                    val candidate = committedCandidates.remove(key)
                        ?: error("The committed Guest candidate is no longer available")
                    val tab = tabs[tabId]
                    if (tab == null) {
                        releaseCommittedCandidate(candidate)
                        "The Guest renderer tab is no longer available"
                    } else {
                        try {
                            val previous = tab.view
                            GuestSurfaceContainer.swap(tab.container, previous, candidate.view)
                            tab.view = candidate.view
                            tab.displayedRevision = candidate.frontRevision
                            // Only the displayed root owns the tab's native
                            // menus. Registering the candidate earlier would
                            // let a discarded refresh displace the still-live
                            // Guest's registration.
                            RendererGuestMenus.register(tabId, candidate.view)
                            // The adopted Guest's first frames race the
                            // surface exactly like the first attach does, but
                            // the attach-time fallback (3 s) may already have
                            // fired while the commit was still mounting the
                            // candidate. Re-arm here so the settle repaint —
                            // or the new bounded deadline — reconfigures the
                            // surface AFTER the Guest actually drew.
                            surfaceRecovery.markNeedsReconfigure(tabId)
                            runCatching { previous?.unmountReactApplication() }
                                .onFailure { AppLog.w(TAG, it) { "failed to unmount replaced view for $tabId" } }
                            AppLog.i(TAG) { "adopted committed guest for $tabId (pid=${Process.myPid()})" }
                            null
                        } catch (e: Exception) {
                            releaseCommittedCandidate(candidate)
                            throw e
                        }
                    }
                } catch (e: Exception) {
                    AppLog.e(TAG, e) { "failed to adopt committed guest for $tabId" }
                    e.message ?: "Failed to adopt the committed guest"
                }
                runCatching { callback?.onAdoptionComplete(error) }
                    .onFailure { AppLog.w(TAG, it) { "failed to deliver adoption reply for $tabId" } }
            }
        }

        override fun discardPackage(tabId: String, attachmentId: String?) {
            val key = PackageKey(tabId, attachmentId.orEmpty())
            stagedPackages.remove(key)
            // A discarded candidate mounted its own root; release it off the
            // binder thread so the unmount runs on the renderer main thread.
            committedCandidates.remove(key)?.let { candidate ->
                mainHandler.post {
                    sweepStaleCommittedCandidates(tabId)
                    releaseCommittedCandidate(candidate)
                }
            }
        }

        override fun setViewport(tabId: String, width: Int, height: Int) {
            mainHandler.post {
                val tab = tabs[tabId] ?: return@post
                surfaceRecovery.onViewportChanged(tabId, tab, width, height)
            }
        }

        override fun surfaceRecreated(tabId: String) {
            mainHandler.post { surfaceRecovery.markNeedsReconfigure(tabId) }
        }

        override fun captureTab(tabId: String, maxWidth: Int): ParcelFileDescriptor? =
            runOnMainAndWait {
                val view = tabs[tabId]?.view ?: return@runOnMainAndWait null
                val width = view.width
                val height = view.height
                if (width <= 0 || height <= 0) return@runOnMainAndWait null
                val full = android.graphics.Bitmap.createBitmap(
                    width,
                    height,
                    android.graphics.Bitmap.Config.ARGB_8888,
                )
                view.draw(android.graphics.Canvas(full))
                val scale = minOf(1f, maxWidth.toFloat() / width)
                val thumbnail = if (scale < 1f) {
                    android.graphics.Bitmap.createScaledBitmap(
                        full,
                        (width * scale).toInt().coerceAtLeast(1),
                        (height * scale).toInt().coerceAtLeast(1),
                        true,
                    ).also { full.recycle() }
                } else {
                    full
                }
                val temp = File.createTempFile("tab-snapshot", ".png", cacheDir)
                try {
                    temp.outputStream().use {
                        thumbnail.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it)
                    }
                    thumbnail.recycle()
                    ParcelFileDescriptor.open(temp, ParcelFileDescriptor.MODE_READ_ONLY)
                        .also { temp.delete() }
                } catch (e: Exception) {
                    temp.delete()
                    throw e
                }
            }

        override fun closeTab(tabId: String) {
            mainHandler.post { closeTabOnMain(tabId) }
        }

        override fun invalidateTab(tabId: String) = runOnMainAndWait {
            closeTabOnMain(tabId)
        }

        override fun registerHost(host: IRendererHost?) {
            this@RendererService.host = host
        }

        override fun resolveCapability(requestId: String, success: Boolean, payloadFd: ParcelFileDescriptor?) {
            payloadFd ?: return
            try {
                val payload = CapabilityPayloadIO.read(payloadFd)
                RendererCapabilityDispatcher.resolve(requestId, success, payload)
            } catch (e: Exception) {
                AppLog.e(TAG, e) { "failed to read capability result $requestId" }
            }
        }

        override fun emitGuestEvent(
            tabId: String,
            frontRevision: String?,
            eventName: String,
            payloadFd: ParcelFileDescriptor?,
        ) {
            payloadFd ?: return
            try {
                val payload = CapabilityPayloadIO.read(payloadFd)
                mainHandler.post {
                    if (tabs.containsKey(tabId)) {
                        RendererGuestEventEmitter.emit(eventName, frontRevision.orEmpty(), payload)
                    }
                }
            } catch (e: Exception) {
                AppLog.e(TAG, e) { "failed to deliver guest event $eventName" }
            }
        }
    }

    /** Removes every root and package for a tab on the renderer main thread. */
    private fun closeTabOnMain(tabId: String) {
        sweepStaleCommittedCandidates(tabId)
        tabs.remove(tabId)?.let { releaseTabSurface(tabId, it) }
        stagedPackages.keys.removeIf { it.tabId == tabId }
        committedCandidates.entries.removeIf { (key, candidate) ->
            if (key.tabId == tabId) {
                releaseCommittedCandidate(candidate)
                true
            } else {
                false
            }
        }
        RendererGuestHolder.remove(tabId)
        AppLog.i(TAG) { "closeTab $tabId (pid=${Process.myPid()})" }
    }

    override fun onCreate() {
        super.onCreate()
        active = this
        application.registerComponentCallbacks(configurationCallbacks)
        RendererCapabilityDispatcher.setTransport { tabId, frontRevision, requestId, moduleId, method, payloadFd ->
            val currentHost = host ?: throw IllegalStateException("The host callback is not registered")
            currentHost.onCapabilityRequest(tabId, frontRevision, requestId, moduleId, method, payloadFd)
        }
    }

    override fun onBind(intent: Intent): IBinder = binder

    override fun onDestroy() {
        if (active === this) active = null
        application.unregisterComponentCallbacks(configurationCallbacks)
        RendererCapabilityDispatcher.setTransport(null)
        mainHandler.post {
            tabs.forEach { (tabId, tab) -> releaseTabSurface(tabId, tab) }
            RendererGuestMenus.dismissAll()
            tabs.clear()
            stagedPackages.clear()
            committedCandidates.values.forEach(::releaseCommittedCandidate)
            committedCandidates.clear()
        }
        super.onDestroy()
    }

    private fun displayContext(): Context {
        val display = getSystemService(DisplayManager::class.java)
            .getDisplay(Display.DEFAULT_DISPLAY)
        return createDisplayContext(display)
    }

    /** Runs on the renderer main thread so React can execute JS cleanup before
     *  the embedded surface and its native resources are released. */
    private fun releaseTabSurface(tabId: String, tab: TabSurface) {
        tapPresentation.release(tabId)
        tab.view?.let { view ->
            RendererGuestMenus.unregister(tabId, view)
            view.unmountReactApplication()
        }
        tab.scvh.release()
    }

    /** Releases a candidate root whose content never became visible. Runs on
     *  the renderer main thread, where React expects lifecycle events. */
    private fun releaseCommittedCandidate(candidate: CommittedCandidate) {
        runCatching { candidate.view.unmountReactApplication() }
            .onFailure { AppLog.w(TAG, it) { "failed to release committed candidate" } }
    }

    /** Retains only the displayed revision and revisions held by live
     *  candidates. Also runs after a failed commit so repeated retries cannot
     *  accumulate unreachable bundle strings in the revision-keyed holder. */
    private fun retainLiveGuestRevisions(tabId: String) {
        val liveRevisions = committedCandidates
            .filter { it.key.tabId == tabId }
            .map { it.value.frontRevision }
        RendererGuestHolder.removeRevisionsExcept(
            tabId,
            liveRevisions + listOfNotNull(tabs[tabId]?.displayedRevision),
        )
    }

    /** Reclaims candidates the Host can never adopt anymore. The Host
     *  abandons a commit after its own watchdog ([HOST_COMMIT_TIMEOUT_SECONDS]
     *  plus scheduling margin); a candidate still unadopted past that is
     *  orphaned (e.g. the Host's failure raced this process's slow mount and
     *  its discard found nothing to remove), so its root is leaked unless the
     *  tab sees further activity. Runs on the renderer main thread. */
    private fun sweepStaleCommittedCandidates(tabId: String) {
        val now = SystemClock.elapsedRealtime()
        committedCandidates.entries.removeIf { (key, candidate) ->
            if (key.tabId == tabId && now - candidate.mountedAtMs >= STALE_CANDIDATE_TTL_MS) {
                AppLog.w(TAG) { "releasing stale committed candidate for $tabId (${candidate.frontRevision})" }
                releaseCommittedCandidate(candidate)
                true
            } else {
                false
            }
        }
    }

    /** Starts this process's RN instance on the ActriumGuestHost component.
     *  loadPackage only stages verified code; commitPackage publishes it and
     *  restarts this root at Home's navigation commit boundary. */
    private fun buildGuestView(context: Context, tabId: String, frontRevision: String): ReactRootView {
        val reactRootView = ReactRootView(context)
        // ReactDelegate does this for Activity-hosted roots. A manually created
        // root defaults to Paper; in the app's bridgeless/Fabric runtime that
        // runs JS with a root tag that Paper never registers, so every
        // UIManager.createView fails with "Root node ... doesn't exist".
        reactRootView.setIsFabric(BuildConfig.IS_NEW_ARCHITECTURE_ENABLED)
        try {
            startGuestApplication(reactRootView, tabId, frontRevision)
            return reactRootView
        } catch (e: Exception) {
            runCatching { reactRootView.unmountReactApplication() }
            throw e
        }
    }

    private fun startGuestApplication(reactRootView: ReactRootView, tabId: String, frontRevision: String) {
        val reactInstanceManager = (application as ReactApplication)
            .reactNativeHost.reactInstanceManager
        // There is no Activity in a renderer process to deliver this lifecycle
        // event. RN explicitly supports a null Activity here; without RESUMED,
        // JS executes but Fabric's frame/layout scheduling remains inactive.
        reactInstanceManager.onHostResume(null)
        val initialProps = Bundle().apply {
            putString("tabId", tabId)
            putString("frontRevision", frontRevision)
        }
        reactRootView.startReactApplication(
            reactInstanceManager,
            GUEST_COMPONENT_NAME,
            initialProps,
        )
    }

    /** Reads guest.bundle.js (or the manifest's entry) out of the verified
     *  .actr zip. Verification already happened in the host; nothing here
     *  trusts the network. */
    private fun extractGuestBundle(bytes: ByteArray, profileJson: String?): String {
        val entryName = profileJson?.let {
            runCatching { JSONObject(it).optString("entry") }.getOrNull()
        }?.takeIf { it.isNotEmpty() } ?: DEFAULT_GUEST_ENTRY
        val temp = File.createTempFile("verified-guest", ".actr", cacheDir)
        try {
            temp.writeBytes(bytes)
            ZipFile(temp).use { zip ->
                val entry = zip.getEntry(entryName)
                    ?: zip.getEntry(DEFAULT_GUEST_ENTRY)
                    ?: throw IllegalArgumentException("$DEFAULT_GUEST_ENTRY not found in the package")
                return zip.getInputStream(entry).bufferedReader().use { it.readText() }
            }
        } finally {
            temp.delete()
        }
    }

    /** Binder calls arrive on a binder thread; SCVH work must happen on the
     *  renderer's main thread. Blocks the caller (host calls off its UI thread). */
    private fun <T> runOnMainAndWait(block: () -> T): T {
        if (Looper.myLooper() == Looper.getMainLooper()) return block()
        val result = AtomicReference<T>()
        val error = AtomicReference<Throwable>()
        val latch = CountDownLatch(1)
        mainHandler.post {
            try {
                result.set(block())
            } catch (t: Throwable) {
                error.set(t)
            } finally {
                latch.countDown()
            }
        }
        check(latch.await(ATTACH_TIMEOUT_SECONDS, TimeUnit.SECONDS)) {
            "Renderer main thread did not answer attachTab in time"
        }
        error.get()?.let { throw it }
        return result.get()
    }

    companion object {
        private const val TAG = "RendererService"
        private const val ATTACH_TIMEOUT_SECONDS = 15L
        private const val GUEST_COMPONENT_NAME = "ActriumGuestHost"
        private const val DEFAULT_GUEST_ENTRY = "guest.bundle.js"

        /** Host-side commit watchdog (RendererProcessPool) plus a generous
         *  margin: a merely stalled host main thread must not lose its
         *  candidate to the sweep before the adopt call arrives. See
         *  [sweepStaleCommittedCandidates]. */
        private const val HOST_COMMIT_TIMEOUT_SECONDS = 20L
        private const val STALE_CANDIDATE_TTL_MS = (HOST_COMMIT_TIMEOUT_SECONDS + 280L) * 1000L
        const val KEY_SURFACE_PACKAGE = "surfacePackage"

        /** The renderer process runs exactly one service instance. */
        @Volatile
        private var active: RendererService? = null

        /** In-process entry point for the Guest Host's settle repaint. The
         *  Guest Host runs in this process, so no binder hop is needed.
         *
         *  Two duties: recover the embedded surface when the host recreated
         *  it, and — because the renderer process has no Activity driving
         *  vsync — force the pending Guest frame to present when a Fabric
         *  commit would otherwise sit unpresented until the next input. */
        fun requestSurfaceReconfigure(tabId: String) {
            val service = active ?: return
            service.mainHandler.post {
                val tab = service.tabs[tabId] ?: return@post
                if (tab.needsReconfigure) {
                    service.surfaceRecovery.requestReconfigure(tabId)
                } else {
                    service.surfaceRecovery.forceFrame(tabId)
                }
            }
        }
    }
}

/** Manifest slots: one process per class so the pool can address them by Intent. */
class RendererService0 : RendererService()
class RendererService1 : RendererService()
class RendererService2 : RendererService()
class RendererService3 : RendererService()
