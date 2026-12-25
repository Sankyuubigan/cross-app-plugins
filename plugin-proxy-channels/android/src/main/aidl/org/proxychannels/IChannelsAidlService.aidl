package org.proxychannels;

/**
 * Signature-protected AIDL: доступен только приложениям, подписанным тем же
 * release keystore (android:permission=...BIND_CHANNELS, protectionLevel=signature).
 * Возвращает JSON { port, user, pass, active_channel } — НИКОГДА не логируется.
 */
interface IChannelsAidlService {
    String getSessionJson();
}
