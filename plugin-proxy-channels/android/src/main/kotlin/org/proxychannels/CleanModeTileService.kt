package org.proxychannels

import android.content.Intent
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService

/**
 * Слой 5: «Чистый режим» в 1 тап — полностью останавливает VpnService.
 * Статус плитки обновляется и по requestListeningState из ProxyVpnService
 * (при старте/остановке VPN), и явно в onStartListening.
 */
class CleanModeTileService : TileService() {
    override fun onStartListening() {
        super.onStartListening()
        qsTile?.let { tile ->
            tile.label = "Чистый режим"
            if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.P) {
                tile.contentDescription = tile.label
            }
            tile.state = if (ProxyVpnService.active) Tile.STATE_ACTIVE else Tile.STATE_INACTIVE
            tile.updateTile()
        }
    }

    override fun onClick() {
        super.onClick()
        stopService(Intent(this, ProxyVpnService::class.java))
        qsTile?.let { tile ->
            tile.state = Tile.STATE_INACTIVE
            tile.updateTile()
        }
    }
}
