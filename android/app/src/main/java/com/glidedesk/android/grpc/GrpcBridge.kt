// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Maps gRPC Envelope payloads to GlideDesk Android JSON wire events (Phase 4 bridge).
package com.glidedesk.android.grpc

import com.glidedesk.android.Proto
import com.glidedesk.proto.Envelope
import com.glidedesk.proto.PacketPayload
import com.glidedesk.proto.PacketType
import org.json.JSONObject

object GrpcBridge {
    // Envelope → JSONObject (inbound: the desktop's messages to the phone)
    fun envelopeToJson(env: Envelope): JSONObject {
        val out = JSONObject()
        out.put("t", packetTypeName(env.type))
        out.put("v", env.version)
        if (env.id.isNotEmpty()) out.put("id", env.id)
        if (env.target.isNotEmpty()) out.put("target", env.target)

        if (!env.payload.isEmpty) {
            val payload = PacketPayload.parseFrom(env.payload)
            when (payload.bodyCase) {
                PacketPayload.BodyCase.WELCOME -> {
                    out.put("sessionKey", payload.welcome.sessionKey)
                    out.put("resumed", payload.welcome.resumed)
                }
                PacketPayload.BodyCase.CLIP_SET -> {
                    out.put("text", payload.clipSet.text)
                    out.put("ts", payload.clipSet.timestamp)
                }
                PacketPayload.BodyCase.ERROR_MSG -> {
                    out.put("code", payload.errorMsg.code)
                    out.put("error", payload.errorMsg.message)
                }
                PacketPayload.BodyCase.PAIR_OK -> {
                    out.put("token", payload.pairOk.token)
                    out.put("macId", payload.pairOk.macId)
                    out.put("macName", payload.pairOk.macName)
                    out.put("os", payload.pairOk.os)
                }
                PacketPayload.BodyCase.PAIR_NONCE -> {
                    out.put("nonce", payload.pairNonce.nonceHex)
                }
                else -> {}
            }
        }
        return out
    }

    fun packetTypeName(type: PacketType): String = when (type) {
        PacketType.PKT_HELLO -> Proto.T.HELLO
        PacketType.PKT_WELCOME -> Proto.T.WELCOME
        PacketType.PKT_BYE -> Proto.T.BYE
        PacketType.PKT_PING -> Proto.T.PING
        PacketType.PKT_PONG -> Proto.T.PONG
        PacketType.PKT_CLIP -> Proto.T.CLIP
        PacketType.PKT_ERROR -> Proto.T.ERROR
        PacketType.PKT_PAIR_START -> Proto.T.PAIR_START
        PacketType.PKT_PAIR_NONCE -> Proto.T.PAIR_NONCE
        PacketType.PKT_PAIR_REVEAL -> Proto.T.PAIR_REVEAL
        PacketType.PKT_PAIR_CONFIRM -> Proto.T.PAIR_CONFIRM
        PacketType.PKT_PAIR_OK -> Proto.T.PAIR_OK
        PacketType.PKT_PAIR_CANCEL -> Proto.T.PAIR_CANCEL
        else -> type.name.lowercase()
    }

    fun strToPacketType(t: String): PacketType = when (t) {
        Proto.T.HELLO -> PacketType.PKT_HELLO
        Proto.T.WELCOME -> PacketType.PKT_WELCOME
        Proto.T.BYE -> PacketType.PKT_BYE
        Proto.T.PING -> PacketType.PKT_PING
        Proto.T.PONG -> PacketType.PKT_PONG
        Proto.T.CLIP -> PacketType.PKT_CLIP
        Proto.T.ERROR -> PacketType.PKT_ERROR
        Proto.T.PAIR_START -> PacketType.PKT_PAIR_START
        Proto.T.PAIR_NONCE -> PacketType.PKT_PAIR_NONCE
        Proto.T.PAIR_REVEAL -> PacketType.PKT_PAIR_REVEAL
        Proto.T.PAIR_CONFIRM -> PacketType.PKT_PAIR_CONFIRM
        Proto.T.PAIR_OK -> PacketType.PKT_PAIR_OK
        Proto.T.PAIR_CANCEL -> PacketType.PKT_PAIR_CANCEL
        else -> PacketType.PKT_UNSPECIFIED
    }
}
