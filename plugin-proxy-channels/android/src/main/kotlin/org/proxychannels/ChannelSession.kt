package org.proxychannels

import java.security.SecureRandom

/** Сессия локального SOCKS5 (порт + auth). Никогда не логируется. */
data class ChannelSession(
    val port: Int,
    val user: String,
    val pass: String,
    val activeChannel: String,
    /** "mihomo" — SOCKS5 с auth; "byedpi" — ciadpi без auth (user/pass пустые). */
    val engine: String = "mihomo"
) {
    fun toJson(): String =
        "{\"port\":$port,\"user\":\"$user\",\"pass\":\"$pass\"," +
            "\"active_channel\":\"$activeChannel\",\"engine\":\"$engine\"}"
}

/**
 * Слой 2 антислежки: случайный эфемерный loopback-порт + CSPRNG auth на сессию.
 * Никаких фиксированных 7897/1080/7904 и системного Wi-Fi/HTTP-прокси.
 */
object ChannelSessionFactory {
    private val rng = SecureRandom()

    fun newSession(activeChannel: String): ChannelSession {
        val port = freeLoopbackPort()
        return ChannelSession(port, hex(16), hex(24), activeChannel)
    }

    /** Сессия DPI-канала: случайный loopback-порт, БЕЗ auth (ciadpi её не поддерживает). */
    fun newByedpiSession(activeChannel: String): ChannelSession =
        ChannelSession(freeLoopbackPort(), "", "", activeChannel, engine = "byedpi")

    private fun freeLoopbackPort(): Int {
        java.net.ServerSocket(0, 1, java.net.InetAddress.getByName("127.0.0.1")).use {
            return it.localPort
        }
    }

    private fun hex(bytes: Int): String {
        val buf = ByteArray(bytes)
        rng.nextBytes(buf)
        return buf.joinToString("") { "%02x".format(it) }
    }
}
