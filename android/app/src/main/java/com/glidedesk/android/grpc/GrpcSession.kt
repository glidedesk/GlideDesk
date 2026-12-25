// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Android gRPC client session (Phase 4) using grpc-okhttp + protobuf-lite.
package com.glidedesk.android.grpc

import com.glidedesk.android.Proto
import com.glidedesk.proto.Envelope
import com.glidedesk.proto.GlideDeskControlGrpc
import com.glidedesk.proto.Hello
import com.glidedesk.proto.PacketPayload
import com.glidedesk.proto.PacketType
import io.grpc.ManagedChannel
import io.grpc.okhttp.OkHttpChannelBuilder
import io.grpc.stub.StreamObserver
import java.security.MessageDigest
import java.security.cert.CertificateException
import java.security.cert.X509Certificate
import java.util.concurrent.TimeUnit
import javax.net.ssl.SSLContext
import javax.net.ssl.X509TrustManager

class GrpcSession(
    private val host: String,
    private val port: Int = Proto.PORT,
    private val expectedFingerprintHex: String,
    private val localId: String,
    private val authToken: String,
    private val onEnvelope: (Envelope) -> Unit,
    private val onClosed: (Throwable?) -> Unit,
) {
    private var channel: ManagedChannel? = null
    private var requestObserver: StreamObserver<Envelope>? = null

    @Volatile var connecting: Boolean = false; private set
    @Volatile var connected: Boolean = false; private set

    fun connect() {
        val sslFactory = pinnedSslContext(expectedFingerprintHex).socketFactory
        val ch = OkHttpChannelBuilder.forAddress(host, port)
            .sslSocketFactory(sslFactory)
            // Both directions: a 10 MiB picture is ~13.3 MiB of base64, and fast files stream as
            // whole chunks too. Only the receive side was limited before, so a send over 4 MiB
            // (grpc's default) failed with a frame error exactly at the picture size we advertise.
            .maxInboundMessageSize(Proto.MAX_PAYLOAD)
            .maxOutboundMessageSize(Proto.MAX_PAYLOAD)
            .keepAliveTime(Proto.PING_MS, TimeUnit.MILLISECONDS)
            .keepAliveTimeout(Proto.TIMEOUT_MS, TimeUnit.MILLISECONDS)
            .keepAliveWithoutCalls(true)
            .build()
        channel = ch
        connecting = true

        val stub = GlideDeskControlGrpc.newStub(ch)
        val reqObs = stub.session(object : StreamObserver<Envelope> {
            override fun onNext(value: Envelope) {
                if (value.type == PacketType.PKT_WELCOME) {
                    connecting = false
                    connected = true
                }
                onEnvelope(value)
            }

            override fun onError(t: Throwable) {
                connecting = false
                connected = false
                onClosed(t)
            }

            override fun onCompleted() {
                connecting = false
                connected = false
                onClosed(null)
            }
        })
        requestObserver = reqObs

        val helloPayload = PacketPayload.newBuilder()
            .setHello(
                Hello.newBuilder()
                    .setVersion(Proto.VERSION)
                    .setFx(true)
                    .setAuthToken(authToken)
                    .build()
            )
            .build()
        reqObs.onNext(
            Envelope.newBuilder()
                .setType(PacketType.PKT_HELLO)
                .setVersion(Proto.VERSION)
                .setId(localId)
                .setPayload(helloPayload.toByteString())
                .build()
        )
    }

    fun send(envelope: Envelope): Boolean {
        val obs = requestObserver ?: return false
        return try {
            obs.onNext(envelope)
            true
        } catch (_: Throwable) {
            false
        }
    }

    fun close() {
        connecting = false
        connected = false
        try {
            requestObserver?.onNext(
                Envelope.newBuilder()
                    .setType(PacketType.PKT_BYE)
                    .setVersion(Proto.VERSION)
                    .setId(localId)
                    .build()
            )
            requestObserver?.onCompleted()
        } catch (_: Throwable) {
        }
        requestObserver = null
        channel?.shutdownNow()
        channel = null
    }

    companion object {
        fun pinnedSslContext(expectedFingerprintHex: String): SSLContext {
            val cleanExpected = expectedFingerprintHex.replace(":", "").uppercase()
            val trustManager = object : X509TrustManager {
                override fun checkClientTrusted(chain: Array<X509Certificate>, authType: String) {}
                override fun checkServerTrusted(chain: Array<X509Certificate>, authType: String) {
                    val cert = chain.firstOrNull() ?: throw CertificateException("no server certificate")
                    if (cleanExpected.isEmpty()) return
                    val digest = MessageDigest.getInstance("SHA-256").digest(cert.encoded)
                    val actual = digest.joinToString("") { "%02X".format(it) }
                    if (actual != cleanExpected) {
                        throw CertificateException("pinned fingerprint mismatch: expected $cleanExpected, got $actual")
                    }
                }
                override fun getAcceptedIssuers(): Array<X509Certificate> = emptyArray()
            }
            return SSLContext.getInstance("TLS").apply {
                init(null, arrayOf(trustManager), null)
            }
        }
    }
}
