package org.proxychannels

import android.content.Intent
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService

/** Слой 5: «Чистый режим» в 1 тап — полностью останавливает VpnService. */
class CleanModeTileService : TileService() {
    override fun onStartListening() {
        super.onStartListening()
        qsTile?.state = if (ProxyVpnService.active) Tile.STATE_ACTIVE else Tile.STATE_INACTIVE
        qsTile?.updateTile()
    }

    override fun onClick() {
        super.onClick()
        stopService(Intent(this, ProxyVpnService::class.java))
        qsTile?.state = Tile.STATE_INACTIVE
        qsTile?.updateTile()
    }
}
