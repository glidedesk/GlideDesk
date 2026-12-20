// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// The phone's side of the session: a gRPC bidirectional stream with the computer's certificate
// pinned, pairing as the initiator (numeric comparison), hello, liveness. Same state machine and
// caller-visible contract as the previous WebSocket version; only the transport changes.
package com.glidedesk.android

import com.glidedesk.android.grpc.GrpcBridge
import com.glidedesk.android.grpc.GrpcSession
import com.glidedesk.proto.Envelope
import com.glidedesk.proto.PacketPayload
import com.glidedesk.proto.PacketType
import com.glidedesk.proto.Hello
import com.glidedesk.proto.Welcome
import com.glidedesk.proto.Bye
import com.glidedesk.proto.Ping
import com.glidedesk.proto.Pong
import com.glidedesk.proto.PairStart
import com.glidedesk.proto.PairNonce
import com.glidedesk.proto.PairReveal
import com.glidedesk.proto.PairConfirm
import com.glidedesk.proto.PairOk
import com.glidedesk.proto.PairCancel
import com.glidedesk.proto.KvmTake
import com.glidedesk.proto.KvmAccept
import com.glidedesk.proto.KvmRefuse
import com.glidedesk.proto.KvmRelease
import com.glidedesk.proto.KvmHome
import com.glidedesk.proto.KvmNext
import com.glidedesk.proto.KvmLock
import com.glidedesk.proto.KvmLayout
import com.glidedesk.proto.KvmCaps
import com.glidedesk.proto.KvmInput
import com.glidedesk.proto.MouseMove
import com.glidedesk.proto.MouseButton
import com.glidedesk.proto.Wheel
import com.glidedesk.proto.KeyDown
import com.glidedesk.proto.KeyUp
import com.glidedesk.proto.KeyVk
import com.glidedesk.proto.Gesture
import com.glidedesk.proto.ClipSet
import com.glidedesk.proto.ClipboardGet
import com.glidedesk.proto.ClipboardSet
import com.glidedesk.proto.ScreenState
import com.glidedesk.proto.ScreenCtl
import com.glidedesk.proto.AudioFrame
import com.glidedesk.proto.FilesBatch
import com.glidedesk.proto.FilesChunk
import com.glidedesk.proto.FilesDone
import com.glidedesk.proto.FileOffer
import com.glidedesk.proto.FileAccept
import com.glidedesk.proto.FileRefuse
import com.glidedesk.proto.FileEnd
import com.glidedesk.proto.FileCancel
import com.glidedesk.proto.FilePull
import com.glidedesk.proto.FilesAck
import com.glidedesk.proto.NotifPolicy
import com.glidedesk.proto.NotifAction
import com.glidedesk.proto.ChatMessage
import com.glidedesk.proto.MeshRoster
import com.glidedesk.proto.MeshHello
import com.glidedesk.proto.MeshStamps
import com.glidedesk.proto.TerminalRequest
import com.glidedesk.proto.AppsWant
import com.glidedesk.proto.AppsList
import com.glidedesk.proto.AppsLaunch
import com.glidedesk.proto.SharedFolder
import com.glidedesk.proto.RezumeAction
import com.glidedesk.proto.ErrorMsg
import com.glidedesk.proto.OkMsg
import com.glidedesk.proto.FileItem
import org.json.JSONObject
import java.security.cert.CertificateException
import java.util.concurrent.Executors
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.TimeUnit

private const val FALLBACK_MS = 5000L
private const val ANSWERING_MS = 3000L

data class PairState(
    val phase: String,
    val address: String,
    val port: Int,
    val name: String,
    val code: String = "",
    val error: String = "",
    val wired: Boolean = false,
    val ble: Boolean = false,
    val qr: Boolean = false,
)

class Link(
    private val store: Store,
    private val events: Events,
) {
    interface Events {
        fun onChange()
        fun onWelcome(host: Host)
        fun onMessage(m: JSONObject)
        fun onClosed(host: Host, code: String?)
    }

    @Volatile var state = "idle"; private set
    @Volatile var message = ""; private set
    @Volatile var pair: PairState? = null; private set
    @Volatile var host: Host? = null; private set
    @Volatile var rttMs: Long? = null; private set
    @Volatile var wired = false; private set
    @Volatile var ble = false; private set
    val connected get() = state == "connected"

    private val exec = Executors.newSingleThreadScheduledExecutor { r -> Thread(r, "td-link").apply { isDaemon = true } }
    private var session: GrpcSession? = null
    private var mode = ""
    private var nw = ""
    private var pairNonce = ""
    private var seenFp = ""
    private var lastRx = 0L
    private var lastCode: String? = null
    private var pinger: ScheduledFuture<*>? = null
    private var resumeKey = ""
    private var pending: GrpcSession? = null
    private var pendingAddress = ""
    private var movedAt = 0L
    var bleRx: () -> Long = { 0L }
    @Volatile private var fxToken = ""
    @Volatile private var fxPlain: Fx.Plain? = null
    private var fxClient: Pair<String, OkHttpClient>? = null

    private fun run(block: () -> Unit) = exec.execute { try { block() } catch (e: Exception) { Log.e("GlideDesk", "link", e) } }

    fun connect(h: Host, usbPort: Int = 0, blePort: Int = 0) = run {
        val viaUsb = usbPort > 0
        val viaBle = blePort > 0
        if (session != null && host?.id == h.id && wired == viaUsb && ble == viaBle && (state == "connecting" || state == "connected")) return@run
        closeSocket()
        pair = null
        host = h
        wired = viaUsb
        ble = viaBle
        openSession(h, viaUsb, viaBle)
        setState("connecting", "")
    }

    fun resume(address: String, port: Int) = run {
        val h = host ?: return@run
        if (state != "connected" || !ble || resumeKey.isEmpty() || pending != null) return@run
        pendingAddress = address
        val hCopy = Host(h.id, h.name, h.os, address, port, h.fp, h.token, System.currentTimeMillis())
        pending = makeSession(hCopy)
        pending?.connect()
    }

    val resuming get() = pending != null

    fun disconnect() = run {
        if (state == "connected") raw(envelope("bye"))
        closeSocket()
        setState("idle", "")
    }

    fun startPairing(address: String, port: Int, name: String, nonce: String = "", viaBle: Boolean = false, qr: Boolean = false) = run {
        closeSocket()
        host = null
        wired = false
        ble = viaBle
        pairNonce = nonce
        pair = PairState("connecting", address, port, name, wired = nonce.isNotEmpty() && !qr, ble = viaBle, qr = qr)
        val h = Host("", name, "", address, port, "", "", System.currentTimeMillis())
        openSession(h, false, viaBle)
        events.onChange()
    }

    fun pairOpening(name: String) {
        pair = PairState("connecting", "", 0, name, ble = true)
        events.onChange()
    }

    fun pairUnreachable(error: String) = run { pairFailed(error) }

    fun confirmCode() = run {
        val p = pair ?: return@run
        if (p.phase != "code" || mode != "pair") return@run
        raw(pairConfirmEnvelope())
        pair = p.copy(phase = "waiting")
        awaitAnswer()
        events.onChange()
    }

    fun cancelPairing() = run {
        val p = pair ?: return@run
        if (mode == "pair" && p.phase != "failed") raw(envelope("pair.cancel"))
        pairTimer?.cancel(false)
        pair = null
        if (mode == "pair") closeSocket()
        events.onChange()
    }

    fun send(m: JSONObject): Boolean {
        val s = session ?: return false
        if (state != "connected") return false
        return try {
            s.send(buildEnvelope(m))
            true
        } catch (_: Exception) {
            false
        }
    }

    private val hot = StringBuilder(96)
    fun sendMove(kind: Int, a: Double, b: Double, smooth: Boolean): Boolean {
        val s = session ?: return false
        if (state != "connected" || !a.isFinite() || !b.isFinite()) return false
        return try {
            s.send(buildKvmEnvelope(kind, a, b, smooth))
            true
        } catch (_: Exception) {
            false
        }
    }

    fun queued(): Long = 0L

    // ---- connection lifecycle ----

    private fun openSession(h: Host, viaUsb: Boolean, viaBle: Boolean) {
        mode = "session"
        nw = ""
        seenFp = ""
        lastCode = null
        session = makeSession(h)
        session?.connect()
    }

    private fun makeSession(h: Host): GrpcSession {
        val addr = if (ble) "127.0.0.1" else h.address
        return GrpcSession(
            host = addr,
            port = h.port,
            expectedFingerprintHex = h.fp,
            localId = store.deviceId,
            authToken = h.token,
            onEnvelope = ::onEnvelope,
            onClosed = ::onGprcClosed,
        )
    }

    fun endpoint(): Pair<String, Int>? {
        val h = host ?: return null
        val addr = if (ble) "127.0.0.1" else h.address
        return addr to h.port
    }

    fun https(): OkHttpClient? {
        val fp = host?.fp ?: return null
        return client(fp).newBuilder().readTimeout(0, TimeUnit.MILLISECONDS).writeTimeout(0, TimeUnit.MILLISECONDS).build()
    }

    class Fx(val base: String, val token: String, val client: OkHttpClient, val address: String, val plain: Plain?) {
        class Plain(val port: Int, val token: String)
    }

    fun fx(): Fx? {
        val token = fxToken
        if (state != "connected" || ble || token.isEmpty()) return null
        val h = host ?: return null
        val (address, port) = endpoint() ?: return null
        if (Proto.GROUP_NETS.any { address.startsWith(it) }) return null
        val fp = h.fp
        val c = synchronized(this) {
            fxClient?.takeIf { it.first == fp }?.second ?: client(fp).newBuilder()
                .readTimeout(30, TimeUnit.SECONDS).writeTimeout(30, TimeUnit.SECONDS)
                .build().also { fxClient = fp to it }
        }
        val hAddr = if (address.contains(':')) "[$address]" else address
        val plain = if (wired) null else fxPlain
        return Fx("https://$hAddr:$port${Proto.FX_PATH}", token, c, address, plain)
    }

    // ---- gRPC inbound ----

    private fun onEnvelope(env: Envelope) {
        lastRx = System.currentTimeMillis()
        val t = GrpcBridge.packetTypeName(env.type)

        when {
            t == Proto.T.WELCOME && session != null -> handleWelcome(env)
            t == Proto.T.WELCOME && pending != null -> {
                val m = GrpcBridge.envelopeToJson(env)
                if (m.optBoolean("resumed")) promotePending() else pending = null
            }
            mode == "pair" -> handlePairMessage(env)
            state == "connected" -> {
                val m = GrpcBridge.envelopeToJson(env)
                events.onMessage(m)
            }
        }
    }

    private fun handleWelcome(env: Envelope) {
        pinger?.cancel(false)
        val h = host ?: return
        if (!env.payload.isEmpty) {
            val payload = PacketPayload.parseFrom(env.payload)
            if (payload.bodyCase == PacketPayload.BodyCase.WELCOME) {
                resumeKey = payload.welcome.sessionKey
            }
        }
        lastRx = System.currentTimeMillis()
        pinger = exec.scheduleWithFixedDelay({
            val now = System.currentTimeMillis()
            val s = session ?: return@scheduleWithFixedDelay
            if (!s.connected) return@scheduleWithFixedDelay
            val limit = if (ble) Proto.BLE_TIMEOUT_MS else Proto.TIMEOUT_MS
            val rx = maxOf(lastRx, if (ble) bleRx() else 0L)
            if (now - rx > limit) {
                Log.i("GlideDesk", "${if (ble) "Bluetooth" else "network"} socket silent for ${now - rx} ms, closing")
                message = "Stopped answering"
                s.close()
                closeAndSetIdle("silence")
            } else {
                try { s.send(envelope("ping")) } catch (_: Exception) { }
            }
        }, Proto.PING_MS, Proto.PING_MS, TimeUnit.MILLISECONDS)
        setState("connected", "")
        events.onWelcome(h)
    }

    private fun handlePairMessage(env: Envelope) {
        val m = GrpcBridge.envelopeToJson(env)
        val t = m.optString("t")
        when (t) {
            Proto.T.PAIR_NONCE -> onNonce(m)
            Proto.T.PAIR_OK -> onPairOk(m)
            Proto.T.PAIR_CANCEL -> pairFailed("Pairing was cancelled on the computer.")
            Proto.T.ERROR -> onError(m)
            Proto.T.PING -> { raw(envelope("pong")); return }
            Proto.T.PONG -> {
                if (m.has("ts")) rttMs = maxOf(0, System.currentTimeMillis() - m.optLong("ts"))
                return
            }
        }
    }

    private fun onNonce(m: JSONObject) {
        val p = pair ?: return
        val nonce = m.optString("nonce")
        if (mode != "pair" || nw.isEmpty() || !Regex("^[0-9a-f]{32,128}$").matches(nonce) || nonce.length % 2 != 0) {
            return pairFailed("The computer sent a bad pairing message.")
        }
        raw(pairRevealEnvelope())
        pair = p.copy(phase = "code", code = Proto.sasCode(seenFp, nw, nonce))
        if (p.wired || p.qr) {
            raw(pairConfirmEnvelope())
            pair = pair?.copy(phase = "waiting")
            awaitAnswer()
        }
        events.onChange()
    }

    private fun onPairOk(m: JSONObject) {
        val p = pair ?: return
        if (mode != "pair" || p.phase != "waiting") return
        val token = m.optString("token")
        val id = m.optString("macId")
        if (token.isEmpty() || id.isEmpty()) return pairFailed("The computer sent a bad pairing message.")
        pairTimer?.cancel(false)
        val peerName = m.optString("macName").takeIf { it.isNotEmpty() && it != "null" }?.take(64) ?: p.name
        val h = if (p.wired || p.ble)
            Host(id, peerName, m.optString("os", "mac"), "127.0.0.1", Proto.PORT, seenFp, token, System.currentTimeMillis())
        else
            Host(id, peerName, m.optString("os", "mac"), p.address, p.port, seenFp, token, System.currentTimeMillis())
        store.putHost(h)
        pair = null
        mode = "session"
        host = h
        wired = p.wired
        ble = p.ble
        setState("connecting", "")
        openSession(h, p.wired, p.ble)
    }

    private fun onGprcClosed(t: Throwable?) {
        val s = session
        session = null
        dropPending()
        if (mode == "pair") {
            val p = pair
            if (p != null && p.phase != "failed") {
                val failMsg = if (p.phase == "connecting")
                    "Couldn't connect to ${p.address}${t?.message?.let { " ($it)" } ?: ""}."
                else "The connection closed."
                pairFailed(failMsg)
            }
            return
        }
        val was = state
        val certErr = t?.let { generateSequence(it) { it.cause }.any { c -> c is CertificateException } } == true
        if (certErr) {
            setState("failed", "${host?.name ?: "The computer"} looks different now. Forget it and pair again.")
        } else {
            val code = lastCode ?: ""
            val msg = when {
                code == Proto.E.BAD_TOKEN -> "${host?.name ?: "The computer"} forgot this phone. Pair again."
                code == Proto.E.BUSY -> "Busy with another device"
                code == Proto.E.REPLACED -> "Another device connected"
                code == Proto.E.RELEASED -> "Disconnected from ${host?.name ?: "the computer"}"
                code == Proto.E.ASLEEP -> "${host?.name ?: "The computer"} is asleep"
                else -> t?.message ?: "Connection closed"
            }
            setState(if (was == "connected" || was == "connecting") "idle" else was, msg)
        }
        if (lastCode == Proto.E.BAD_TOKEN) host?.let { store.forgetHost(it.id) }
        host?.let { events.onClosed(it, lastCode) }
    }

    private fun onError(m: JSONObject) {
        val code = m.optString("code")
        lastCode = code
        if (mode == "pair") return pairFailed(pairErrors[code] ?: "Pairing failed ($code).")
        message = when (code) {
            Proto.E.BAD_TOKEN -> "${host?.name ?: "The computer"} forgot this phone. Pair again."
            Proto.E.BUSY -> m.optString("message").ifEmpty { "Busy with another device" }
            Proto.E.REPLACED -> m.optString("message").ifEmpty { "Another device connected" }
            Proto.E.RELEASED -> "Disconnected from ${host?.name ?: "the computer"}"
            Proto.E.ASLEEP -> "${host?.name ?: "The computer"} is asleep"
            else -> "Closed ($code)"
        }
        if (code == Proto.E.BAD_TOKEN) host?.let { store.forgetHost(it.id) }
    }

    private val pairErrors = mapOf(
        Proto.E.PAIR_REFUSED to "Pairing was refused.",
        Proto.E.PAIR_TIMEOUT to "Pairing timed out.",
        Proto.E.BUSY to "That computer is busy pairing with another device.",
        Proto.E.VERSION_MISMATCH to "That computer runs a different GlideDesk version. Update both.",
    )

    private fun pairFailed(error: String) {
        val p = pair ?: return
        pairTimer?.cancel(false)
        pair = p.copy(phase = "failed", error = error, code = "")
        closeSocket()
        events.onChange()
    }

    private fun awaitAnswer() {
        pairTimer?.cancel(false)
        pairTimer = exec.schedule({
            val p = pair
            if (p != null && p.phase == "waiting") pairFailed("The computer didn't answer. Try again.")
        }, Proto.PAIR_ANSWER_MS, TimeUnit.MILLISECONDS)
    }

    private fun closeAndSetIdle(reason: String?) {
        session = null
        dropPending()
        if (reason != null && message.isEmpty()) message = reason
        state = "idle"
        events.onChange()
        host?.let { events.onClosed(it, lastCode) }
    }

    private fun dropPending() {
        pending?.close()
        pending = null
    }

    private fun promotePending() {
        val p = pending ?: return
        pending = null
        session = p
        ble = false
        movedAt = System.currentTimeMillis()
        host?.let { h ->
            if (h.address != pendingAddress) { h.address = pendingAddress; store.putHost(h) }
        }
        Log.i("GlideDesk", "session moved to $pendingAddress")
        events.onChange()
    }

    private fun closeSocket() {
        pinger?.cancel(false)
        session?.close()
        session = null
        fxToken = ""
        fxPlain = null
        val wasConnected = state == "connected"
        if (wasConnected) state = "idle"
        dropPending()
        if (wasConnected) host?.let { events.onClosed(it, "local") }
    }

    private fun raw(env: Envelope) {
        session?.send(env)
    }

    // ---- protobuf envelope builders ----

    private fun envelope(type: String): Envelope {
        val b = Envelope.newBuilder()
            .setType(GrpcBridge.strToPacketType(type))
            .setVersion(Proto.VERSION)
            .setId(store.deviceId)
        val h = host
        val payload = when (type) {
            Proto.T.HELLO -> PacketPayload.newBuilder()
                .setHello(
                    com.glidedesk.proto.Hello.newBuilder()
                        .setVersion(Proto.VERSION)
                        .setSessionKey(resumeKey)
                        .setResume(resumeKey.isNotEmpty())
                        .setFx(true)
                        .setFxPlain(fxPlain != null)
                        .setAuthToken(h?.token ?: "")
                        .build()
                )
                .build()
            Proto.T.BYE -> PacketPayload.newBuilder()
                .setBye(com.glidedesk.proto.Bye.newBuilder().build()).build()
            Proto.T.PING -> PacketPayload.newBuilder()
                .setPing(com.glidedesk.proto.Ping.newBuilder().setNonce(System.currentTimeMillis()).build())
                .build()
            Proto.T.PONG -> PacketPayload.newBuilder()
                .setPong(com.glidedesk.proto.Pong.newBuilder().setNonce(System.currentTimeMillis()).build())
                .build()
            else -> null
        }
        if (payload != null) b.payload = payload.toByteString()
        return b.build()
    }

    private fun pairConfirmEnvelope(): Envelope {
        val payload = PacketPayload.newBuilder()
            .setPairConfirm(com.glidedesk.proto.PairConfirm.newBuilder().setAccept(true).build())
            .build()
        return Envelope.newBuilder()
            .setType(PacketType.PKT_PAIR_CONFIRM)
            .setVersion(Proto.VERSION)
            .setId(store.deviceId)
            .setPayload(payload.toByteString())
            .build()
    }

    private fun pairRevealEnvelope(): Envelope {
        val payload = PacketPayload.newBuilder()
            .setPairReveal(
                com.glidedesk.proto.PairReveal.newBuilder()
                    .setNonceHex(nw)
                    .setCommitHex(Proto.commitOf(nw))
                    .setFingerprint(if (nw.isNotEmpty()) seenFp else "")
                    .setName(store.deviceName)
                    .setOs(Proto.OS)
                    .build()
            )
            .build()
        return Envelope.newBuilder()
            .setType(PacketType.PKT_PAIR_REVEAL)
            .setVersion(Proto.VERSION)
            .setId(store.deviceId)
            .setPayload(payload.toByteString())
            .build()
    }

    /** Encode the JSON message into a protobuf Envelope using the typed oneof. */
    private fun buildEnvelope(m: JSONObject): Envelope {
        val t = m.optString("t", "")
        val b = Envelope.newBuilder()
            .setType(GrpcBridge.strToPacketType(t))
            .setVersion(m.optInt("v", Proto.VERSION))
            .setId(if (m.has("id") && !m.isNull("id")) m.optString("id") else store.deviceId)
            .setTarget(if (m.has("target") && !m.isNull("target")) m.optString("target") else "")

        // Build payload oneof. The server's wire_to_payload decoder handles the
        // well-known types; anything not mapped here is simply not decoded on the
        // Rust side (same _ => {} fallback) — the oneof body is empty and the
        // type string in the Envelope header still identifies it.
        val p = PacketPayload.newBuilder()
        when (t) {
            // KVM input
            "k.mm", "remote.mm", "in.mm" -> p.kvmInput = KvmInput.newBuilder().setMm(MouseMove.newBuilder().setDx(m.optDouble("dx",0.0)).setDy(m.optDouble("dy",0.0)).build()).build()
            "k.md", "remote.md", "in.md" -> p.kvmInput = KvmInput.newBuilder().setMd(MouseButton.newBuilder().setButton(m.optInt("b",0)).build()).build()
            "k.mu", "remote.mu", "in.mu" -> p.kvmInput = KvmInput.newBuilder().setMu(MouseButton.newBuilder().setButton(m.optInt("b",0)).build()).build()
            "k.wh", "remote.wh" -> p.kvmInput = KvmInput.newBuilder().setWh(Wheel.newBuilder().setDelta(m.optDouble("dx",0.0)).build()).build()
            "k.kd", "in.kd" -> p.kvmInput = KvmInput.newBuilder().setKd(KeyDown.newBuilder().setVk(m.optInt("vk",0)).setMods(m.optInt("mods",0)).build()).build()
            "k.ku", "in.ku" -> p.kvmInput = KvmInput.newBuilder().setKu(KeyUp.newBuilder().setVk(m.optInt("vk",0)).setMods(m.optInt("mods",0)).build()).build()
            "k.kvk" -> p.kvmInput = KvmInput.newBuilder().setKvk(KeyVk.newBuilder().setVk(m.optInt("vk",0)).setCh(m.optString("ch","")).setIm(m.optString("im","")).setMods(m.optInt("mods",0)).build()).build()
            "k.gesture" -> p.kvmInput = KvmInput.newBuilder().setGesture(Gesture.newBuilder().setDirection(m.optString("k","")).build()).build()
            // Handover
            "kvm.take" -> p.kvmTake = KvmTake.newBuilder().setMouse(m.optBoolean("mouse",false)).setKeyboard(m.optBoolean("keyboard",false)).setVia(m.optString("via","")).setEdgeAt(m.optDouble("edge_at",0.0)).build()
            "kvm.accept" -> p.kvmAccept = KvmAccept.newBuilder().build()
            "kvm.refuse" -> p.kvmRefuse = KvmRefuse.newBuilder().setWhy(m.optString("why","")).build()
            "kvm.release" -> p.kvmRelease = KvmRelease.newBuilder().build()
            "kvm.home" -> p.kvmHome = KvmHome.newBuilder().build()
            "kvm.next" -> p.kvmNext = KvmNext.newBuilder().setRoute(m.optString("route","")).setTo(m.optString("to","")).setOffset(m.optDouble("offset",0.0)).build()
            "kvm.lock" -> p.kvmLock = KvmLock.newBuilder().setOn(m.optBoolean("on",false)).build()
            "kvm.layout" -> p.kvmLayout = KvmLayout.newBuilder().setSide(m.optString("side","")).setAlong(m.optDouble("along",0.0)).setScreenW(m.optDouble("sw",0.0)).setScreenH(m.optDouble("sh",0.0)).build()
            "kvm.caps" -> p.kvmCaps = KvmCaps.newBuilder().setOn(m.optBoolean("on",false)).setNumLock(m.optBoolean("num_lock",false)).build()
            // Clipboard
            "clip" -> p.clipSet = ClipSet.newBuilder().setText(m.optString("text","")).setTimestamp(m.optLong("ts",0)).setOrigin(m.optString("o","")).build()
            "clip.policy" -> p.notifPolicy = NotifPolicy.newBuilder().setAccept(m.optBoolean("accept",false)).build()
            "clipboard.get" -> p.clipboardGet = ClipboardGet.newBuilder().build()
            "clipboard.set" -> p.clipboardSet = ClipboardSet.newBuilder().setContent(m.optString("content","")).setKind(m.optString("kind","")).build()
            // Screen
            "screen.state" -> p.screenState = ScreenState.newBuilder().setOn(m.optBoolean("on",false)).setMode(m.optString("mode","")).setRemote(m.optBoolean("remote",false)).build()
            "screen.ctl" -> p.screenCtl = ScreenCtl.newBuilder().setShare(m.optBoolean("on",false)).setMode(m.optString("mode","")).setClose(m.optBoolean("close",false)).build()
            // Files (desktop)
            "files.batch" -> {
                val items = m.optJSONArray("d") ?: org.json.JSONArray()
                val protoItems = ArrayList<FileItem>()
                for (i in 0 until items.length()) {
                    val it = items.getJSONObject(i)
                    protoItems.add(FileItem.newBuilder().setFileId(it.optString("file_id","")).setName(it.optString("name","")).setSize(it.optLong("size",0)).build())
                }
                p.filesBatch = FilesBatch.newBuilder().setBatchId(m.optString("batch_id","")).setTarget(m.optString("target","")).setTotalBytes(m.optLong("total_bytes",0)).addAllBatchFiles(protoItems).build()
            }
            "files.chunk" -> p.filesChunk = FilesChunk.newBuilder().setBatchId(m.optString("batch_id","")).setFileId(m.optString("file_id","")).setOffset(m.optLong("offset",0)).setLength(m.optInt("len",0)).build()
            "files.done" -> p.filesDone = FilesDone.newBuilder().setBatchId(m.optString("batch_id","")).setFileId(m.optString("file_id","")).setPath(m.optString("path","")).build()
            "file.offer" -> p.fileOffer = FileOffer.newBuilder().setId(m.optString("id","")).setName(m.optString("name","")).setSize(m.optLong("size",0)).setDrop(m.optString("drop","")).setBatch(m.optString("batch","")).setRelPath(m.optString("rel","")).setIndex(m.optInt("index",0)).setCount(m.optInt("count",0)).build()
            "file.accept" -> p.fileAccept = FileAccept.newBuilder().setId(m.optString("id","")).build()
            "file.refuse" -> p.fileRefuse = FileRefuse.newBuilder().setId(m.optString("id","")).setWhy(m.optString("why","")).build()
            "file.end" -> p.fileEnd = FileEnd.newBuilder().setId(m.optString("id","")).setSha256(m.optString("sha256","")).build()
            "file.cancel" -> p.fileCancel = FileCancel.newBuilder().setBatchId(m.optString("batch_id","")).setPause(m.optBoolean("pause",false)).build()
            "file.pull" -> p.filePull = FilePull.newBuilder().setId(m.optString("id","")).setFailed(m.optBoolean("failed",false)).build()
            // Phone files (same proto types, different JSON keys)
            "fclip.offer" -> p.fileOffer = FileOffer.newBuilder().setId(m.optString("id","")).setName(m.optString("name","")).setSize(m.optLong("bytes",0)).setDrop(m.optString("drop","")).setBatch(m.optString("batch","")).setRelPath(m.optString("rel","")).setIndex(m.optInt("index",0)).setCount(m.optInt("files",0)).build()
            "fclip.paste" -> p.fileAccept = FileAccept.newBuilder().setId(m.optString("id","")).build()
            "fclip.gone" -> p.fileRefuse = FileRefuse.newBuilder().setId(m.optString("id","")).build()
            // Notifications / hub
            "notif.policy" -> p.notifPolicy = NotifPolicy.newBuilder().setAccept(m.optBoolean("accept",false)).build()
            "notif.action" -> p.notifAction = NotifAction.newBuilder().setId(m.optString("id","")).setText(m.optString("text","")).build()
            "hub.policy" -> p.hubPolicy = HubPolicyMessage.newBuilder().setCalls(m.optBoolean("calls",false)).setMessages(m.optBoolean("messages",false)).setMedia(m.optBoolean("media",false)).setFiles(m.optBoolean("files",false)).setBt(m.optBoolean("bt",false)).build()
            "hub.state" -> p.hubState = HubStateMessage.newBuilder().setOpens(m.optBoolean("opens",false)).build()
            "hub.ask" -> p.hubAsk = HubAskMessage.newBuilder().setWhat(m.optString("what","")).build()
            "hub.set" -> p.hubSet = HubSetMessage.newBuilder().setWhat(m.optString("what","")).setOn(m.optBoolean("on",false)).build()
            "hub.bt" -> p.hubBt = HubBtMessage.newBuilder().setAddress(m.optString("address","")).setUnpair(m.optBoolean("unpair",false)).build()
            // Calls
            "call.state" -> p.callState = CallStateMessage.newBuilder().setState(m.optString("state","")).setNumber(m.optString("number","")).setName(m.optString("name","")).setSince(m.optLong("since",0)).build()
            "call.do" -> p.callDo = CallDoMessage.newBuilder().setAction(m.optString("a","")).setNumber(m.optString("number","")).setOn(m.optBoolean("on",false)).build()
            "call.done" -> p.callDone = CallDoneMessage.newBuilder().setAction(m.optString("a","")).setOk(m.optBoolean("ok",false)).build()
            "call.log" -> p.callLog = CallLogMessage.newBuilder().setCount(m.optInt("count",0)).build()
            // Messages
            "sms.threads" -> p.smsThreads = SmsThreadsMessage.newBuilder().setLimit(m.optInt("limit",0)).build()
            "sms.thread" -> p.smsThread = SmsThreadMessage.newBuilder().setId(m.optString("id","")).setBefore(m.optLong("before",0)).setLimit(m.optInt("limit",0)).setMore(m.optBoolean("more",false)).build()
            "sms.send" -> p.smsSend = SmsSendMessage.newBuilder().setTo(m.optString("to","")).setBody(m.optString("body","")).setRef(m.optString("ref","")).build()
            "sms.new" -> p.smsNew = SmsNewMessage.newBuilder().setThread(m.optString("thread","")).setMessage(m.optString("msg","")).build()
            // Contacts / media / FS
            "contacts" -> p.contacts = ContactsMessage.newBuilder().setQuery(m.optString("query","")).setLimit(m.optInt("limit",0)).build()
            "media.list" -> p.mediaList = MediaListMessage.newBuilder().setKind(m.optString("kind","")).setBefore(m.optString("before","")).setLimit(m.optInt("limit",0)).build()
            "media.thumb" -> p.mediaThumb = MediaThumbMessage.newBuilder().addAllIds(emptyList()).build()
            "media.save" -> p.mediaSave = MediaSaveMessage.newBuilder().addAllIds(emptyList()).build()
            "media.delete" -> p.mediaDelete = MediaDeleteMessage.newBuilder().addAllIds(emptyList()).build()
            "fs.list" -> p.fsList = FsListMessage.newBuilder().setPath(m.optString("path","")).setHidden(m.optBoolean("hidden",false)).build()
            "fs.do" -> p.fsDo = FsDoMessage.newBuilder().setAction(m.optString("action","")).setPath(m.optString("path","")).setName(m.optString("name","")).build()
            "fs.save" -> p.fsSave = FsSaveMessage.newBuilder().build()
            "fs.expect" -> p.fsExpect = FsExpectMessage.newBuilder().setBatch(m.optString("batch","")).setPath(m.optString("path","")).build()
            // Shared folders
            "share.offer" -> p.sharedFolder = SharedFolder.newBuilder().setOn(m.optBoolean("on",false)).setPort(m.optInt("port",0)).setSecret(m.optString("secret","")).setName(m.optString("name","")).build()
            "share.set" -> p.sharedFolder = SharedFolder.newBuilder().setServe(m.optBoolean("serve",false)).build()
            // ReZume
            "rz.policy" -> p.rezumeAction = RezumeAction.newBuilder().setOn(m.optBoolean("on",false)).build()
            "rz.clear" -> p.rezumeAction = RezumeAction.newBuilder().setOn(false).build()
            "rz.take" -> p.rezumeAction = RezumeAction.newBuilder().setOn(true).build()
            "rz.done" -> p.okMsg = OkMsg.newBuilder().setOk(m.optBoolean("ok",false)).build()
            "rz.offer" -> p.rezumeOffer = RzOfferMessage.newBuilder().setId(m.optString("id","")).setTitle(m.optString("title","")).setApp(m.optString("app","")).build()
            // Mesh
            "mesh.roster" -> p.meshRoster = MeshRoster.newBuilder().addAllPeers(buildList {
                val peers = m.optJSONArray("peers")
                if (peers != null) for (i in 0 until peers.length()) add(peers.getString(i))
            }).build()
            "mesh.hello" -> p.meshHello = MeshHello.newBuilder().setToken(m.optString("token","")).build()
            "mesh.stamps" -> p.meshStamps = MeshStamps.newBuilder().addAllPeers(buildList {
                val d = m.optJSONArray("d")
                if (d != null) for (i in 0 until d.length()) add(d.getString(i))
            }).build()
            // Audio
            "phone.sound" -> {
                val pArr = m.optJSONArray("p")
                val data = if (pArr != null && pArr.length() > 0) {
                    val sb2 = StringBuilder()
                    for (i in 0 until pArr.length()) sb2.append(pArr.getInt(i).toChar())
                    com.google.protobuf.ByteString.copyFrom(sb2.toString().toByteArray())
                } else com.google.protobuf.ByteString.EMPTY
                p.audioFrame = AudioFrame.newBuilder().setData(data).setPts(m.optLong("pts",0)).setCodec(m.optString("codec","")).build()
            }
            "phone.sound.want" -> p.audioPolicy = AudioPolicyMessage.newBuilder().setAccept(m.optBoolean("accept",false)).build()
            // Chat
            "chat" -> p.chatMessage = ChatMessage.newBuilder().setId(m.optString("id","")).setText(m.optString("text","")).setTimestamp(m.optLong("ts",0)).build()
            // Terminal
            "terminal" -> p.terminalRequest = TerminalRequest.newBuilder().setVk(m.optInt("vk",0)).setDown(m.optBoolean("down",false)).setExtended(m.optBoolean("extended",false)).build()
            // Apps
            "apps.want" -> p.appsWant = AppsWant.newBuilder().build()
            "apps.list" -> p.appsList = AppsList.newBuilder().setApps(m.optBoolean("apps",false)).build()
            "apps.launch" -> p.appsLaunch = AppsLaunch.newBuilder().setName(m.optString("name","")).setId(m.optString("id","")).build()
            // Drag policy — proto type not yet defined
            // "drag.policy" → no protobuf body yet
            // Remote / pointer — proto types not yet defined; server decodes by PacketType header
            // "remote.hello" and "remote.release" → no protobuf body yet
            // Phone info/wake — proto types not yet defined
            // "phone.info" and "phone.wake" → no protobuf body yet
            // Shared folder set
            "share.set" -> p.sharedFolder = SharedFolder.newBuilder().setServe(m.optBoolean("serve",false)).build()
            // Unmapped types: server will decode by PacketType header, no oneof body
            else -> {}
        }
        b.payload = p.build().toByteString()
        return b.build()
    }

    /** Build a KVM input envelope directly (hot path, no JSON). */
    private fun buildKvmEnvelope(kind: Int, a: Double, b: Double, smooth: Boolean): Envelope {
        val ev = KvmInput.newBuilder()
        when (kind) {
            0 -> ev.mm = MouseMove.newBuilder().setDx(a).setDy(b).build()
            1 -> ev.wh = Wheel.newBuilder().setDelta(a).build()
            2 -> ev.mm = MouseMove.newBuilder().setDx(a).setDy(b).build()
        }
        val payload = PacketPayload.newBuilder().setKvmInput(ev.build()).build()
        return Envelope.newBuilder()
            .setType(when (kind) { 0 -> PacketType.PKT_K_MM; 1 -> PacketType.PKT_K_WH; 2 -> PacketType.PKT_K_MM; else -> PacketType.PKT_UNSPECIFIED })
            .setVersion(Proto.VERSION)
            .setId(store.deviceId)
            .setPayload(payload.toByteString())
            .build()
    }

    private fun setState(s: String, msg: String) {
        state = s
        message = msg
        events.onChange()
    }

    // ---- OkHttp (still needed for https() and fx() fast-file client) ----

    private fun client(pinFp: String?): OkHttpClient {
        val trust = object : javax.net.ssl.X509TrustManager {
            override fun checkClientTrusted(chain: Array<out javax.net.ssl.X509Certificate>?, authType: String?) {}
            override fun checkServerTrusted(chain: Array<out javax.net.ssl.X509Certificate>, authType: String?) {
                val fp = Proto.sha256(chain[0].encoded).hex()
                seenFp = fp
                if (pinFp != null && fp != pinFp) throw CertificateException("identity changed")
            }
            override fun getAcceptedIssuers(): Array<javax.net.ssl.X509Certificate> = arrayOf()
        }
        val ssl = javax.net.ssl.SSLContext.getInstance("TLS").apply { init(null, arrayOf(trust), null) }
        return OkHttpClient.Builder()
            .sslSocketFactory(ssl.socketFactory, trust)
            .hostnameVerifier { _, _ -> true }
            .connectTimeout(5, TimeUnit.SECONDS)
            .readTimeout(0, TimeUnit.MILLISECONDS)
            .build()
    }
}
