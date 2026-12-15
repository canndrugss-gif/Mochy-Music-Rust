// RustAudioBridge.kt
//
// Mochy Music is free software: you can redistribute it and/or modify it under
// the terms of the GNU General Public License as published by the Free Software
// Foundation, version 3 (https://www.gnu.org/licenses/gpl-3.0.html).
//
// Part of Mochy Music (https://github.com/realidkroo/Mochy-Music), a fork of
// ViviMusic built on Metrolist. Original authors keep their credit.
//
// Stage 3 of the Rust audio engine bring-up: this bridge mirrors the song you
// hear on one native deck, pre-buffers the next queue item on the other deck,
// and runs the native equal-power crossmix between them near the transition.
// Once a deck is open and synced, the Rust AAudio output takes over the sound
// and the Media3 player is muted; Media3 still keeps the MediaSession and the
// notification, and any source the engine cannot read falls back to Media3
// sound. Logcat tag "RustEngine" shows preload, promotion and output state.

package com.mochyy.mochymusic.playback.rust

import android.content.Context
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.Player
import androidx.media3.exoplayer.ExoPlayer
import com.mochyy.mochymusic.constants.RustDspBypassKey
import com.mochyy.mochymusic.eq.AudioFxService
import com.mochyy.mochymusic.eq.EqualizerService
import com.mochyy.mochymusic.eq.audio.SpatialMode
import com.mochyy.mochymusic.eq.data.FilterType
import com.mochyy.mochymusic.eq.data.ParametricEQ
import com.mochyy.mochymusic.playback.custom.CustomStreamResult
import com.mochyy.mochymusic.rust.AudioFxParams
import com.mochyy.mochymusic.rust.BeatAnalysis
import com.mochyy.mochymusic.rust.EqBand
import com.mochyy.mochymusic.rust.FilterKind
import com.mochyy.mochymusic.utils.dataStore
import com.mochyy.mochymusic.rust.AudioSource
import com.mochyy.mochymusic.rust.Deck
import com.mochyy.mochymusic.rust.EngineCallback
import com.mochyy.mochymusic.rust.MochyEngine
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import timber.log.Timber

class RustAudioBridge(
    private val context: Context,
    private val playerFlow: StateFlow<ExoPlayer?>,
    /** looks up the resolved stream of a media id, the same map playback itself uses */
    private val streamOf: (String) -> CustomStreamResult?,
    /** the transition length the service is using right now; 0 means transitions are off */
    private val crossmixDurationMs: () -> Long = { 0L },
    /** resolves a queue item's stream ahead of playback, so the idle deck is ready in time */
    private val resolveStream: suspend (MediaItem) -> CustomStreamResult? = { streamOf(it.mediaId) },
    /** the app equalizer design, pushed live into the Rust DSP chain (stage 4) */
    private val equalizerService: EqualizerService? = null,
    /** the app audio fx settings, mirrored into the Rust DSP chain (stage 5) */
    private val audioFxService: AudioFxService? = null,
    /** the current song's normalization boost in dB, 0 when off */
    private val normalizeBoostDb: () -> Float = { 0f },
    /** app volume after the volume curve and replaygain, for the rust master gain */
    private val masterGain: () -> Float = { 1f },
    /** rust could not make this song audible; the service reloads it on media3 for real */
    private val onAudibleFallback: (String, String) -> Unit = { _, _ -> },
) {
    companion object {
        private const val TAG = "RustEngine"

        /** the native library is only built for arm64-v8a so far; other ABIs keep media3 */
        fun isNativeLibraryAvailable(): Boolean =
            android.os.Build.SUPPORTED_ABIS.any { it == "arm64-v8a" }
        // the engine output format: 48 kHz stereo is what phones mix at natively
        private const val OUTPUT_RATE = 48_000u
        private const val OUTPUT_CHANNELS: UByte = 2u
        // how long to wait for playback to resolve a stream before giving up on a song
        private const val STREAM_RESOLVE_TIMEOUT_MS = 15_000L
        private const val STREAM_RESOLVE_POLL_MS = 400L
        // the next song may not be resolved until playback gets near it, so preload waits longer
        private const val PRELOAD_RESOLVE_TIMEOUT_MS = 180_000L
        private const val PRELOAD_READY_TIMEOUT_MS = 120_000L
        private const val CROSSMIX_MONITOR_MS = 250L
        // preload late enough that Crossmix beat analysis gets the network and CPU first
        private const val PRELOAD_LEAD_MS = 120_000L
        // the raw Rust path skips Media3 loudness processing, so it plays quieter;
        // this preamp lift brings the level back in line (stage 4)
        private const val LOUDNESS_COMPENSATION_DB = 4.0f
        // closer than this, opening the deck directly beats downloading the whole song first
        private const val PRELOAD_SKIP_DOWNLOAD_MS = 45_000L
    }

    private val appContext = context.applicationContext
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)

    /** the native engine, created off the main thread; null until it is ready or if it failed to load */
    @Volatile
    private var engine: MochyEngine? = null
    @Volatile private var eqDesign: ParametricEQ? = null
    @Volatile private var dspBypass = false
    private val eqListener: (ParametricEQ?) -> Unit = { design ->
        eqDesign = design
        applyDsp()
    }

    @Volatile
    private var engineFailed = false

    /** songs rust failed on; media3 keeps those audible, no retry loop */
    private val failedMediaIds = mutableSetOf<String>()

    /** true once the native engine loaded; the silence source waits for this */
    fun isEngineReady(): Boolean = engine != null && !engineFailed

    /** visualizer bands from the rust mixer while it owns the sound, null otherwise */
    fun spectrumBands(): FloatArray? {
        if (!outputActive) return null
        val bands = runCatching { engine?.spectrumBands() }.getOrNull() ?: return null
        return FloatArray(bands.size) { bands[it] }
    }

    private fun failAudible(mediaId: String, why: String) {
        val first = synchronized(failedMediaIds) { failedMediaIds.add(mediaId) }
        releaseOutputTakeover()
        if (first) {
            Timber.tag(TAG).w("rust fallback to media3 for %s: %s", mediaId, why)
            onAudibleFallback(mediaId, why)
        }
    }

    @Volatile
    private var released = false

    /** the media id currently mirrored on the active deck ("" = none) */
    @Volatile
    private var mirroredMediaId: String = ""

    /** decks alternate: the current song lives on [activeDeck], the next one preloads on the other */
    @Volatile
    private var activeDeck: Deck = Deck.A

    @Volatile
    private var nextMediaId: String = ""

    @Volatile
    private var nextDeckReady = false

    @Volatile
    private var crossmixStartedFor: String = ""

    /** Rust beat grids by media id, filled after a deck opens; null = no clear pulse */
    private val beatCache = mutableMapOf<String, BeatAnalysis?>()

    @Volatile
    private var preloadWaiter: CompletableDeferred<Long>? = null

    @Volatile
    private var preloadWaiterUrl: String = ""

    /** true while the Rust AAudio output is the audible path and Media3 is muted */
    @Volatile
    private var outputActive = false

    /** players muted for the takeover, with the volume to give back on fallback */
    private val mutedPlayers = mutableMapOf<ExoPlayer, Float>()

    private var openJob: Job? = null
    private var preloadDeferJob: Job? = null
    private var preloadJob: Job? = null
    private var monitorJob: Job? = null
    private var promoteJob: Job? = null
    private var attachedPlayer: ExoPlayer? = null

    private val listener = object : Player.Listener {
        override fun onMediaItemTransition(mediaItem: MediaItem?, reason: Int) {
            val player = attachedPlayer ?: return
            val id = mediaItem?.mediaId.orEmpty()
            if (id.isNotEmpty()) openMirror(id, player.isPlaying) else stopMirror()
        }

        override fun onIsPlayingChanged(isPlaying: Boolean) {
            val e = engine ?: return
            if (mirroredMediaId.isEmpty()) return
            val deck = activeDeck
            val incoming = otherDeck(deck)
            val mixing = crossmixStartedFor.isNotEmpty()
            scope.launch(Dispatchers.IO) {
                runCatching {
                    if (isPlaying) {
                        e.play(deck)
                        if (mixing) e.play(incoming)
                    } else {
                        e.pause(deck)
                        if (mixing) e.pause(incoming)
                    }
                }.onFailure { Timber.tag(TAG).w(it, "deck %s play/pause mirror failed", deck.name) }
            }
        }

        override fun onTimelineChanged(timeline: androidx.media3.common.Timeline, reason: Int) {
            val player = attachedPlayer ?: return
            if (mirroredMediaId.isNotEmpty()) schedulePreload(player)
        }

        override fun onPlaybackStateChanged(playbackState: Int) {
            if (playbackState != Player.STATE_ENDED && playbackState != Player.STATE_IDLE) return
            stopMirror()
        }

        override fun onPositionDiscontinuity(oldPosition: Player.PositionInfo, newPosition: Player.PositionInfo, reason: Int) {
            if (reason != Player.DISCONTINUITY_REASON_SEEK) return
            val e = engine ?: return
            val player = attachedPlayer ?: return
            if (mirroredMediaId.isEmpty()) return
            val positionMs = player.currentPosition
            val deck = activeDeck
            scope.launch(Dispatchers.IO) {
                runCatching { e.seek(deck, positionMs.coerceAtLeast(0L).toULong()) }
                    .onSuccess { Timber.tag(TAG).d("deck %s seeked to %d ms (asked %d)", deck.name, it.toLong(), positionMs) }
                    .onFailure { Timber.tag(TAG).w(it, "deck %s seek mirror failed", deck.name) }
            }
        }
    }

    /** events from the native engine, arriving on its own threads */
    private inner class BridgeCallback : EngineCallback {
        override fun onTrackEnded(deck: Deck) {
            Timber.tag(TAG).d("deck %s finished its source", deck.name)
        }

        override fun onCrossmixProgress(alpha: Float) {
            if (alpha == 0f || alpha == 1f) {
                Timber.tag(TAG).d("native crossmix progress %.0f%%", alpha * 100f)
            }
        }

        override fun onUnderrun() {
            Timber.tag(TAG).d("output underrun")
        }

        override fun onError(message: String) {
            Timber.tag(TAG).w("engine error: %s", message)
            // a decode error mid-song must not leave a silent track behind the
            // media3 silence source; hand the song back to media3 (audit)
            if (outputActive && mirroredMediaId.isNotEmpty()) {
                failAudible(mirroredMediaId, "engine error: $message")
            }
        }

        override fun onPreloadReady(url: String, bytes: ULong) {
            Timber.tag(TAG).d("preloaded %.1f MB", bytes.toDouble() / 1_048_576.0)
            if (url == preloadWaiterUrl) preloadWaiter?.complete(bytes.toLong())
        }
    }

    /** call once from the service; keeps following the active player (crossfades swap it) */
    fun start() {
        equalizerService?.addDesignListener(eqListener)
        scope.launch(Dispatchers.IO) {
            var last: AudioFxParams? = null
            var lastGain = -1f
            while (isActive) {
                val fx = currentFxParams()
                if (fx != null && fx != last) {
                    last = fx
                    engine?.let { e -> runCatching { e.setAudioFx(fx) } }
                }
                val gain = masterGain()
                if (gain != lastGain) {
                    lastGain = gain
                    engine?.let { e -> runCatching { e.setMasterGain(gain) } }
                }
                delay(400)
            }
        }
        scope.launch {
            context.dataStore.data
                .map { it[RustDspBypassKey] ?: false }
                .distinctUntilChanged()
                .collect { bypass ->
                    dspBypass = bypass
                    applyDsp()
                }
        }
        // create the engine off the main thread; loading the library takes a moment the first time
        scope.launch(Dispatchers.IO) {
            val created = runCatching {
                val cacheDir = java.io.File(appContext.cacheDir, "rust-engine").apply { mkdirs() }
                MochyEngine(cacheDir.absolutePath, OUTPUT_RATE, OUTPUT_CHANNELS).also { engine ->
                    engine.setEventCallback(BridgeCallback())
                }
            }.onFailure {
                engineFailed = true
                Timber.tag(TAG).w(it, "rust engine unavailable, mirroring stays off (non arm64-v8a build?)")
            }.getOrNull()
            if (created != null) {
                engine = created
                applyDsp()
                currentFxParams()?.let { fx -> runCatching { created.setAudioFx(fx) } }
                Timber.tag(TAG).i("rust engine %s ready (48 kHz stereo, dual-deck shadow crossmix)", created.version())
            }
            if (released) {
                created?.destroy()
            } else if (created != null) {
                // the player may have been followed before the native library finished loading
                scope.launch {
                    val player = attachedPlayer ?: return@launch
                    val item = player.currentMediaItem ?: return@launch
                    if (mirroredMediaId.isEmpty()) {
                        openMirror(item.mediaId, player.isPlaying)
                    } else {
                        schedulePreload(player)
                        startCrossmixMonitor()
                    }
                }
            }
        }

        // attach to whichever player is active now, and re-attach whenever a crossfade swaps it
        scope.launch {
            playerFlow.collect { player ->
                attachedPlayer?.removeListener(listener)
                attachedPlayer = player
                if (player != null) {
                    if (outputActive) mutePlayer(player)
                    player.addListener(listener)
                    Timber.tag(TAG).d("following the active player")
                    // a song may already be playing when the bridge starts or the player swaps
                    val item = player.currentMediaItem
                    if (item != null) openMirror(item.mediaId, player.isPlaying) else stopMirror()
                } else {
                    stopMirror()
                }
            }
        }
    }

    /** pushes the current EQ design, preamp compensation and bypass into the Rust DSP chain */
    private fun applyDsp() {
        val e = engine ?: return
        val design = eqDesign
        runCatching {
            e.setEq(
                design?.bands.orEmpty().filter { it.enabled }.map { band ->
                    EqBand(
                        kind = when (band.filterType) {
                            FilterType.PK -> FilterKind.PEAK
                            FilterType.LSC -> FilterKind.LOW_SHELF
                            FilterType.HSC -> FilterKind.HIGH_SHELF
                            FilterType.LPQ -> FilterKind.LOW_PASS
                            FilterType.HPQ -> FilterKind.HIGH_PASS
                        },
                        freqHz = band.frequency,
                        gainDb = band.gain,
                        q = band.q,
                    )
                }
            )
            e.setPreamp(((design?.preamp ?: 0.0) + LOUDNESS_COMPENSATION_DB).toFloat())
            // no separate bass-boost setting in the app; the loudness preset is an EQ design
            e.setBassBoost(0f, 100f)
            e.setDspBypass(dspBypass)
            Timber.tag(TAG).i("dsp applied: bands=%d bypass=%s", design?.bands?.size ?: 0, dspBypass)
        }.onFailure { Timber.tag(TAG).w(it, "applying dsp failed") }
    }

    private fun currentFxParams(): AudioFxParams? {
        val fx = audioFxService ?: return null
        return AudioFxParams(
            eightDEnabled = fx.eightD.enabled,
            eightDSpeedHz = fx.eightD.rotationSpeedHz,
            eightDDepth = fx.eightD.depth,
            loudnessEnabled = fx.loudness.enabled,
            loudnessBoostDb = fx.loudness.boostDb,
            loudnessCompression = fx.loudness.compression,
            normalizeBoostDb = if (fx.normalize) normalizeBoostDb() else 0f,
            reverbEnabled = fx.reverb.enabled,
            reverbMix = fx.reverb.mix,
            reverbRoomSize = fx.reverb.roomSize,
            reverbDamping = fx.reverb.damping,
            reverbWet = fx.reverb.wet,
            reverbDry = fx.reverb.dry,
            reverbWidth = fx.reverb.width,
            spatialEnabled = fx.spatial.enabled && !fx.stage.enabled,
            spatialSpeakers = fx.spatial.mode == SpatialMode.Speakers,
            spatialCutoffHz = fx.spatial.cutoffHz,
            spatialFeedDb = fx.spatial.feedDb,
            spatialAmount = fx.spatial.amount,
            spatialMono = fx.spatial.mono,
        )
    }

    private fun otherDeck(deck: Deck): Deck = if (deck == Deck.A) Deck.B else Deck.A

    /** estimates the beat grid from the cached copy, once per song, off the main thread */
    private fun analyzeBeats(mediaId: String, source: AudioSource) {
        synchronized(beatCache) { if (beatCache.containsKey(mediaId)) return }
        scope.launch(Dispatchers.IO) {
            val e = engine ?: return@launch
            // background priority: beat analysis belongs on the efficiency cores,
            // never competing with the audible decks (audit 2026-12-14)
            val oldPriority = android.os.Process.getThreadPriority(android.os.Process.myTid())
            android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_BACKGROUND)
            val analysis = try {
                runCatching { e.analyzeBeats(source) }
            } finally {
                android.os.Process.setThreadPriority(oldPriority)
            }
                .onFailure { Timber.tag(TAG).d(it, "beat analysis failed for %s", mediaId) }
                .getOrNull()
            synchronized(beatCache) { beatCache[mediaId] = analysis }
            if (analysis != null) {
                Timber.tag(TAG).i(
                    "beat grid %s: %.1f BPM, confidence %.2f, cue %d ms, %d beats",
                    mediaId, analysis.bpm, analysis.confidence,
                    analysis.cueMs.toLong(), analysis.beatsMs.size,
                )
            }
        }
    }

    private fun beatGridOf(mediaId: String): BeatAnalysis? =
        synchronized(beatCache) { beatCache[mediaId] }?.takeIf { it.confidence > 0.08f }

    /**
     * Mirrors [mediaId] on the active deck. If it is the song already preloaded
     * on the other deck, that deck is promoted instead of reopening the source.
     * The audible output stays with Media3 during this shadow stage.
     */
    private fun openMirror(mediaId: String, playing: Boolean) {
        if (mediaId.isEmpty() || engineFailed) return
        if (synchronized(failedMediaIds) { mediaId in failedMediaIds }) return
        if (mediaId == mirroredMediaId) {
            attachedPlayer?.let { schedulePreload(it) }
            return
        }
        if (mediaId == nextMediaId && nextDeckReady) {
            promoteNextDeck(mediaId, playing)
            return
        }

        openJob?.cancel()
        preloadJob?.cancel()
        promoteJob?.cancel()
        mirroredMediaId = mediaId
        nextMediaId = ""
        nextDeckReady = false
        crossmixStartedFor = ""
        val deck = activeDeck
        openJob = scope.launch(Dispatchers.IO) {
            val e = engine ?: return@launch
            // the resolved-stream map can miss songs media3 prepared on its own
            // (autoplay, crossfade player swap); resolve it ourselves like preload
            // does instead of declaring the stream lost (phone report 2026-12-14)
            val stream = streamOf(mediaId)
                ?: withContext(Dispatchers.Main) { attachedPlayer?.currentMediaItem }
                    ?.takeIf { it.mediaId == mediaId }
                    ?.let { item -> runCatching { resolveStream(item) }.getOrNull() }
                ?: awaitResolvedStream(mediaId, STREAM_RESOLVE_TIMEOUT_MS)
            if (stream == null) {
                // media3 has the real source when routing returned null (youtube),
                // so park rust quietly instead of reloading (audit 2026-12-14)
                Timber.tag(TAG).d("no stream for %s, deck %s parked, media3 keeps the sound", mediaId, deck.name)
                synchronized(failedMediaIds) { failedMediaIds.add(mediaId) }
                releaseOutputTakeover()
                return@launch
            }
            val source = engineSourceOf(stream)
            if (source == null) {
                Timber.tag(TAG).d(
                    "deck %s skips %s (%s): the engine reads plain files and progressive streams only so far",
                    deck.name,
                    mediaId,
                    skipReason(stream),
                )
                // dash/hls/drm keep their real media3 source, so no reload is
                // needed; just park rust for this song
                synchronized(failedMediaIds) { failedMediaIds.add(mediaId) }
                releaseOutputTakeover()
                Timber.tag(TAG).d("rust parked for %s: %s", mediaId, skipReason(stream))
                return@launch
            }
            if (!isActive || released || mediaId != mirroredMediaId) return@launch
            var openError: String? = null
            val info = runCatching { e.open(deck, source) }
                .onFailure {
                    Timber.tag(TAG).w(it, "deck %s could not open %s", deck.name, mediaId)
                    openError = it.message ?: it.javaClass.simpleName
                }
                .getOrNull() ?: run {
                    failAudible(mediaId, "deck open failed: $openError")
                    return@launch
                }
            runCatching {
                e.setDeckGain(otherDeck(deck), 0f)
                e.setDeckGain(deck, 1f)
            }
            // sync the deck to where the audible player already is, then take over the sound
            val positionMs = withContext(Dispatchers.Main) { attachedPlayer?.currentPosition ?: 0L }
            if (positionMs > 1_000L) {
                runCatching { e.seek(deck, positionMs.toULong()) }
                    .onFailure { Timber.tag(TAG).w(it, "deck %s sync seek failed", deck.name) }
            }
            if (playing) runCatching { e.play(deck) }
            analyzeBeats(mediaId, source)
            ensureOutputTakeover()
            Timber.tag(TAG).i(
                "deck %s mirrors %s: %s, %d Hz, %d ch, %.1f s%s",
                deck.name,
                mediaId,
                info.codec,
                info.sampleRate.toInt(),
                info.channels.toInt(),
                info.durationMs.toDouble() / 1000.0,
                if (playing) ", playing" else ", paused",
            )
            scope.launch { attachedPlayer?.let { schedulePreload(it) } }
        }
        startCrossmixMonitor()
    }

    /** the next queue item after the player's current one, or null at the end of the queue */
    private fun nextQueueMediaId(player: ExoPlayer): String? {
        val nextIndex = player.nextMediaItemIndex
        if (nextIndex == C.INDEX_UNSET) return null
        return player.getMediaItemAt(nextIndex).mediaId.takeIf { it.isNotEmpty() }
    }

    /**
     * Pre-buffers the next queue item into the Rust cache, then opens it paused
     * on the idle deck so the transition never waits on network or decode.
     */
    private fun schedulePreload(player: ExoPlayer) {
        if (engineFailed || released || mirroredMediaId.isEmpty()) return
        // let Crossmix beat analysis have the network and CPU first; preload near the end
        val remainingMs = if (player.duration > 0L) player.duration - player.currentPosition else 0L
        if (remainingMs > PRELOAD_LEAD_MS) {
            if (preloadDeferJob?.isActive != true) {
                preloadDeferJob = scope.launch {
                    delay(remainingMs - PRELOAD_LEAD_MS)
                    attachedPlayer?.let { schedulePreload(it) }
                }
            }
            return
        }
        val nextId = nextQueueMediaId(player) ?: run {
            nextMediaId = ""
            nextDeckReady = false
            return
        }
        if (nextId == mirroredMediaId) {
            // repeat-one: the active deck already holds this song; a second copy
            // would only fight it, so the idle deck stays parked for now
            nextMediaId = ""
            nextDeckReady = false
            return
        }
        if (nextId == nextMediaId && (nextDeckReady || preloadJob?.isActive == true)) return

        preloadJob?.cancel()
        nextMediaId = nextId
        nextDeckReady = false
        val deck = otherDeck(activeDeck)
        val forCurrent = mirroredMediaId
        val nextItem = player.getMediaItemAt(player.nextMediaItemIndex)
        preloadJob = scope.launch(Dispatchers.IO) {
            val e = engine ?: return@launch
            // resolve it ourselves: waiting for Media3 to prepare the next song is too late,
            // the deck would only open after the crossmix window has already passed
            val stream = runCatching { resolveStream(nextItem) }.getOrNull()
                ?: awaitResolvedStream(nextId, PRELOAD_RESOLVE_TIMEOUT_MS)
            if (stream == null) {
                Timber.tag(TAG).d("next song %s never resolved, deck %s stays idle", nextId, deck.name)
                return@launch
            }
            val source = engineSourceOf(stream)
            if (source == null) {
                Timber.tag(TAG).d("deck %s skips next %s (%s)", deck.name, nextId, skipReason(stream))
                return@launch
            }
            if (!isActive || released || nextId != nextMediaId || forCurrent != mirroredMediaId) return@launch

            val remainingAtPreloadMs = withContext(Dispatchers.Main) {
                val p = attachedPlayer
                if (p != null && p.duration > 0L) p.duration - p.currentPosition else Long.MAX_VALUE
            }
            if (source is AudioSource.Url && remainingAtPreloadMs > PRELOAD_SKIP_DOWNLOAD_MS) {
                val waiter = CompletableDeferred<Long>()
                preloadWaiter = waiter
                preloadWaiterUrl = source.url
                runCatching { e.preloadNext(source.url, source.headers) }
                    .onFailure { Timber.tag(TAG).w(it, "preload_next failed for %s", nextId) }
                val bytes = withTimeoutOrNull(PRELOAD_READY_TIMEOUT_MS) { waiter.await() }
                if (preloadWaiter === waiter) {
                    preloadWaiter = null
                    preloadWaiterUrl = ""
                }
                if (bytes == null) {
                    Timber.tag(TAG).d("preload of %s timed out; opening deck %s anyway", nextId, deck.name)
                }
            }
            if (!isActive || released || nextId != nextMediaId || forCurrent != mirroredMediaId) return@launch
            val info = runCatching { e.open(deck, source) }
                .onFailure { Timber.tag(TAG).w(it, "deck %s could not preload %s", deck.name, nextId) }
                .getOrNull() ?: return@launch
            runCatching { e.setDeckGain(deck, 0f) }
            nextDeckReady = true
            analyzeBeats(nextId, source)
            Timber.tag(TAG).i(
                "deck %s preloaded next %s: %s, %.1f s, %d buffered frames",
                deck.name,
                nextId,
                info.codec,
                info.durationMs.toDouble() / 1000.0,
                runCatching { e.deckBufferedFrames(deck).toLong() }.getOrDefault(0L),
            )
        }
    }

    /**
     * Watches the audible player's clock and starts the native crossmix when
     * the remaining time fits the service's transition length. This is still a
     * shadow mix: Media3 makes the sound, Rust proves the blend and timing.
     */
    private fun startCrossmixMonitor() {
        if (monitorJob?.isActive == true) return
        monitorJob = scope.launch {
            while (isActive && !released) {
                delay(CROSSMIX_MONITOR_MS)
                val player = attachedPlayer ?: continue
                val e = engine ?: continue
                if (!player.isPlaying || mirroredMediaId.isEmpty()) continue
                if (!nextDeckReady || nextMediaId.isEmpty()) continue
                val pair = "$mirroredMediaId>$nextMediaId"
                if (crossmixStartedFor == pair) continue
                val durationMs = player.duration
                if (durationMs <= 0L) continue
                val positionMs = player.currentPosition
                val remainingMs = durationMs - positionMs
                val wantedMs = crossmixDurationMs().coerceIn(0L, 30_000L)
                if (wantedMs <= 0L || remainingMs <= 0L) continue
                // start the blend on an outgoing beat when Rust found a grid
                val outgoing = beatGridOf(mirroredMediaId)
                val startAtMs = outgoing?.beatsMs
                    ?.map { it.toLong() }
                    ?.firstOrNull { it >= durationMs - wantedMs }
                    ?: (durationMs - wantedMs)
                if (positionMs < startAtMs) continue

                val from = activeDeck
                val to = otherDeck(from)
                val incomingId = nextMediaId
                crossmixStartedFor = pair
                Timber.tag(TAG).i(
                    "native shadow crossmix deck %s -> %s over %d ms (%s -> %s)",
                    from.name,
                    to.name,
                    remainingMs,
                    mirroredMediaId,
                    incomingId,
                )
                val incoming = beatGridOf(incomingId)
                scope.launch(Dispatchers.IO) {
                    runCatching {
                        // cue the incoming deck at its first strong beat, not at 0
                        val cueMs = incoming?.cueMs?.toLong() ?: 0L
                        if (cueMs > 0L) e.seek(to, cueMs.toULong())
                        e.play(to)
                        e.crossmixTo(from, to, remainingMs.coerceAtLeast(1L).toULong())
                        Timber.tag(TAG).i(
                            "beat crossmix: out %.1f BPM, in %.1f BPM, cue %d ms",
                            outgoing?.bpm ?: 0f, incoming?.bpm ?: 0f, cueMs,
                        )
                    }.onFailure {
                        crossmixStartedFor = ""
                        Timber.tag(TAG).w(it, "native crossmix failed to start")
                    }
                }
                promoteJob?.cancel()
                promoteJob = scope.launch {
                    delay(remainingMs.coerceAtLeast(1L))
                    if (!released && crossmixStartedFor == pair && nextMediaId == incomingId) {
                        promoteNextDeck(incomingId, attachedPlayer?.isPlaying == true)
                    }
                }
            }
        }
    }

    /** makes the preloaded deck the active one and parks the old deck */
    private fun promoteNextDeck(mediaId: String, playing: Boolean) {
        val e = engine ?: return
        val oldDeck = activeDeck
        val newDeck = otherDeck(oldDeck)
        activeDeck = newDeck
        mirroredMediaId = mediaId
        nextMediaId = ""
        nextDeckReady = false
        crossmixStartedFor = ""
        promoteJob?.cancel()
        Timber.tag(TAG).i("deck %s promoted for %s", newDeck.name, mediaId)
        scope.launch(Dispatchers.IO) {
            runCatching {
                e.setDeckGain(newDeck, 1f)
                e.setDeckGain(oldDeck, 0f)
                e.stop(oldDeck)
                if (playing) e.play(newDeck) else e.pause(newDeck)
            }.onFailure { Timber.tag(TAG).w(it, "deck promotion failed for %s", mediaId) }
        }
        attachedPlayer?.let {
            if (outputActive) mutePlayer(it)
            schedulePreload(it)
        }
        startCrossmixMonitor()
    }

    /** starts the Rust AAudio output and mutes Media3; on failure Media3 keeps the sound */
    private suspend fun ensureOutputTakeover() {
        val e = engine ?: return
        if (outputActive) {
            withContext(Dispatchers.Main) { attachedPlayer?.let { mutePlayer(it) } }
            return
        }
        val started = runCatching { e.startOutput() }
            .onFailure { Timber.tag(TAG).w(it, "rust output unavailable, Media3 keeps the sound") }
            .isSuccess
        if (!started) return
        outputActive = true
        withContext(Dispatchers.Main) { attachedPlayer?.let { mutePlayer(it) } }
        Timber.tag(TAG).i("rust AAudio output active, Media3 muted")
    }

    private fun mutePlayer(player: ExoPlayer) {
        if (!mutedPlayers.containsKey(player)) mutedPlayers[player] = player.volume
        player.volume = 0f
    }

    /** stops the Rust output and gives Media3 its volume back */
    private fun releaseOutputTakeover() {
        if (!outputActive && mutedPlayers.isEmpty()) return
        outputActive = false
        val e = engine
        scope.launch(Dispatchers.IO) { runCatching { e?.stopOutput() } }
        scope.launch {
            mutedPlayers.forEach { (player, volume) -> runCatching { player.volume = volume } }
            mutedPlayers.clear()
        }
        Timber.tag(TAG).i("rust output released, Media3 sound restored")
    }

    private fun skipReason(stream: CustomStreamResult): String = when {
        stream.isDash -> "dash"
        stream.isHls -> "hls"
        stream.widevineLicense != null -> "drm"
        stream.decryptionKey != null -> "encrypted"
        else -> "storage scheme"
    }

    /** stops mirroring on both decks */
    private fun stopMirror() {
        if (mirroredMediaId.isEmpty() && nextMediaId.isEmpty()) return
        mirroredMediaId = ""
        nextMediaId = ""
        nextDeckReady = false
        crossmixStartedFor = ""
        openJob?.cancel()
        preloadJob?.cancel()
        promoteJob?.cancel()
        openJob = null
        preloadJob = null
        promoteJob = null
        preloadDeferJob?.cancel()
        releaseOutputTakeover()
        val e = engine ?: return
        scope.launch(Dispatchers.IO) {
            runCatching {
                e.stop(Deck.A)
                e.stop(Deck.B)
            }
        }
    }

    /** the stream is resolved while Media3 prepares, so give it a moment when it has to */
    private suspend fun awaitResolvedStream(mediaId: String, timeoutMs: Long): CustomStreamResult? =
        withTimeoutOrNull(timeoutMs) {
            var result = streamOf(mediaId)
            while (result == null && isActive && !released) {
                delay(STREAM_RESOLVE_POLL_MS)
                result = streamOf(mediaId)
            }
            result
        }

    private fun engineSourceOf(stream: CustomStreamResult): AudioSource? {
        val url = stream.streamUrl
        return when {
            url.startsWith("file:", ignoreCase = true) -> {
                val path = android.net.Uri.parse(url).path
                    // a plain absolute path with no scheme is fine too
                    ?: url.removePrefix("file://")
                if (path.isNullOrBlank()) null else AudioSource.File(path)
            }
            url.startsWith("http:", ignoreCase = true) || url.startsWith("https:", ignoreCase = true) ->
                when {
                    // dash and hls come as many small pieces and drm needs the system cdm; Media3 keeps those
                    stream.isDash || stream.isHls || stream.widevineLicense != null || stream.decryptionKey != null -> null
                    else -> AudioSource.Url(url, stream.headers.map { (k, v) -> com.mochyy.mochymusic.rust.HttpHeader(k, v) })
                }
            else -> null
        }
    }

    /** call from the service's onDestroy; safe to call twice */
    fun release() {
        equalizerService?.removeDesignListener(eqListener)
        if (released) return
        released = true
        openJob?.cancel()
        preloadJob?.cancel()
        preloadDeferJob?.cancel()
        monitorJob?.cancel()
        promoteJob?.cancel()
        // give Media3 its sound back before the engine goes away
        if (outputActive) {
            outputActive = false
            runCatching { engine?.stopOutput() }
        }
        mutedPlayers.forEach { (player, volume) -> runCatching { player.volume = volume } }
        mutedPlayers.clear()
        attachedPlayer?.removeListener(listener)
        attachedPlayer = null
        val e = engine
        engine = null
        // a fresh scope: cancelling the bridge scope first could cancel the destroy itself
        CoroutineScope(Dispatchers.IO).launch {
            runCatching { e?.destroy() }
        }
        scope.cancel()
        Timber.tag(TAG).d("bridge released")
    }
}
