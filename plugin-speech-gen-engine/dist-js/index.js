import { invoke } from '@tauri-apps/api/core';
// ─── TTS commands ───────────────────────────────────────────────────────
export async function ttsSpeak(preset, voice, instruct, speed, text, language) {
    return invoke('plugin:speech|tts_speak', {
        preset,
        voice,
        instruct,
        speed,
        text,
        language,
    });
}
export async function ttsPresets() {
    return invoke('plugin:speech|tts_presets');
}
export async function ttsCapabilities() {
    return invoke('plugin:speech|tts_capabilities');
}
export async function ttsUnload() {
    return invoke('plugin:speech|tts_unload');
}
export async function ttsSaveWav(path, data) {
    return invoke('plugin:speech|tts_save_wav', { path, data });
}
export async function ttsDownloadEngine(backendId, dest) {
    return invoke('plugin:speech|tts_download_engine', {
        backendId,
        dest,
    });
}
/** Локальный статус движка с диска (без сети). Работает мгновенно и оффлайн. */
export async function ttsGetEngineStatus() {
    return invoke('plugin:speech|tts_get_engine_status');
}
/**
 * Удаляет папку бэкенда движка `<dest>/<backendId>`. Папка моделей не трогается.
 * Движок предварительно выгружается (на Windows живой .exe удалить нельзя).
 */
export async function ttsDeleteEngine(backendId, dest) {
    return invoke('plugin:speech|tts_delete_engine', {
        backendId,
        dest,
    });
}
export async function ttsDownloadModel(preset, dest) {
    return invoke('plugin:speech|tts_download_model', { preset, dest });
}
export async function ttsEngineBackends() {
    return invoke('plugin:speech|tts_engine_backends');
}
export async function ttsListModels(modelsDir) {
    return invoke('plugin:speech|tts_list_models', { modelsDir });
}
export async function ttsListVoices(modelsDir) {
    return invoke('plugin:speech|tts_list_voices', { modelsDir });
}
export async function ttsAddVoice(args) {
    return invoke('plugin:speech|tts_add_voice', {
        modelsDir: args.modelsDir,
        name: args.name,
        srcAudio: args.srcAudio,
        refText: args.refText,
        avatar: args.avatar,
        denoise: args.denoise,
        denoiseStrength: args.denoiseStrength,
    });
}
export async function ttsDeleteVoice(modelsDir, id) {
    return invoke('plugin:speech|tts_delete_voice', { modelsDir, id });
}
export async function ttsUpdateVoice(args) {
    return invoke('plugin:speech|tts_update_voice', {
        modelsDir: args.modelsDir,
        id: args.id,
        name: args.name,
        refText: args.refText,
        avatar: args.avatar,
        srcAudio: args.srcAudio,
        denoise: args.denoise,
        denoiseStrength: args.denoiseStrength,
    });
}
export async function ttsVoiceAvatar(modelsDir, id) {
    return invoke('plugin:speech|tts_voice_avatar', {
        modelsDir,
        id,
    });
}
export async function ttsVoiceAudio(modelsDir, id) {
    return invoke('plugin:speech|tts_voice_audio', { modelsDir, id });
}
export async function ttsVoiceTrimmedAudio(modelsDir, id, backend) {
    return invoke('plugin:speech|tts_voice_trimmed_audio', {
        modelsDir,
        id,
        backend,
    });
}
export async function ttsCheckUpdate() {
    return invoke('plugin:speech|tts_check_update');
}
export async function ttsDefaultDirs() {
    return invoke('plugin:speech|tts_default_dirs');
}
export async function ttsGetSettings() {
    return invoke('plugin:speech|tts_get_settings');
}
export async function ttsSaveSettings(settings) {
    return invoke('plugin:speech|tts_save_settings', { settings });
}
// ─── STT commands ───────────────────────────────────────────────────────
export async function sttGetSettings() {
    return invoke('plugin:speech|stt_get_settings');
}
export async function sttSaveSettings(settings) {
    return invoke('plugin:speech|stt_save_settings', { settings });
}
export async function sttStart() {
    return invoke('plugin:speech|stt_start');
}
export async function sttStop() {
    return invoke('plugin:speech|stt_stop');
}
export async function sttGetStatus() {
    return invoke('plugin:speech|stt_get_status');
}
export async function sttInjectText(text) {
    return invoke('plugin:speech|stt_inject_text', { text });
}
export async function dialogGetSettings() {
    return invoke('plugin:speech|dialog_get_settings');
}
export async function dialogSaveSettings(settings) {
    return invoke('plugin:speech|dialog_save_settings', { settings });
}
/** Скачивает движок speech.cpp (SHA-256 контроль) и возвращает путь к speech.exe. */
export async function dialogDownloadEngine(destDir) {
    return invoke('plugin:speech|dialog_download_engine', { destDir: destDir ?? '' });
}
/** Скачивает GGUF Haru напрямую с Hugging Face в destDir; возвращает путь к файлу. */
export async function dialogDownloadModel(model, destDir) {
    return invoke('plugin:speech|dialog_download_model', { model, destDir: destDir ?? '' });
}
/** Локальный статус модели (диск, без сети). */
export async function dialogModelStatus(model, destDir) {
    return invoke('plugin:speech|dialog_model_status', { model, destDir: destDir ?? '' });
}
/** Запускает (или переиспользует) `speech serve`, возвращает HTTP-порт. */
export async function dialogStart() {
    return invoke('plugin:speech|dialog_start');
}
export async function dialogStop() {
    return invoke('plugin:speech|dialog_stop');
}
export async function dialogStatus() {
    return invoke('plugin:speech|dialog_status');
}
// Регистрируем Web Components при импорте пакета.
import './web-components';
