/** Результат синтеза: WAV-байты + время генерации (сек). */
export interface TtsSpeakResult {
    wav: number[];
    seconds: number;
}
/** Настройки TTS-движка (сериализуется в tts_settings.json, app-config dir). */
export interface TtsSettings {
    engine_dir?: string;
    models_dir?: string;
    engine_backend?: string;
    preset?: string;
}
/** Пресет модели (TTS или STT) из speech_models.json. */
export interface TtsPreset {
    id: string;
    label: string;
    backend: string;
    has_codec: boolean;
    has_voice: boolean;
    voice_type: string;
    builtin_voices: string[];
    supports_instruct: boolean;
    supports_russian: boolean;
    size: string;
}
/** Информация о доступном бинаре движка CrispASR. */
export interface EngineBackendInfo {
    id: string;
    label: string;
    asset_name: string;
    url: string;
    tag: string;
}
/** Статус установки пресета в папке моделей. */
export interface InstalledModel {
    id: string;
    label: string;
    installed: boolean;
    has_model: boolean;
    has_codec: boolean;
    has_voice: boolean;
    voice_type: string;
    size: string;
    supports_russian: boolean;
}
/** Запись хранилища голосов. */
export interface VoiceInfo {
    id: string;
    name: string;
    path: string;
    ref_text: string;
    has_avatar: boolean;
    created_at: string;
}
/** Результат проверки обновлений движка. */
export interface CheckUpdateResult {
    ok: boolean;
    error?: string;
    latest?: string;
    engines?: Array<{
        id: string;
        label: string;
        installed: boolean;
        installed_version: string | null;
        latest_version: string;
        update_available: boolean;
    }>;
}
/** Бэкенд движка, найденный сканированием папки на диске. */
export interface InstalledEngineBackend {
    id: string;
    installed_version: string | null;
}
/**
 * Локальный статус движка: читается ТОЛЬКО с диска, без сети.
 *
 * Отдельная команда от `ttsCheckUpdate` (которая ходит в GitHub): «что лежит
 * на диске» и «какая версия свежее в облаке» — разные вопросы, и отсутствие
 * сети не должно превращать установленный движок в «не установлен».
 */
export interface EngineStatusInfo {
    engine_dir: string;
    selected_backend: string;
    installed: boolean;
    installed_version: string | null;
    installed_backends: InstalledEngineBackend[];
    models_dir: string;
}
/** Результат удаления бэкенда движка. */
export interface DeleteEngineResult {
    /** Освобождённый размер в байтах; `null` — размер не удалось посчитать. */
    freed_bytes: number | null;
    path: string;
}
/** Пути по умолчанию (относительно exe хоста). */
export interface DefaultDirs {
    engine_dir: string;
    models_dir: string;
}
/** Возможности загруженного движка (адаптивно по серверу CrispASR). */
export interface Capabilities {
    language: boolean;
}
/** Настройки STT (stt_settings.json рядом с exe). */
export interface SttSettings {
    hotkey_code?: number;
    hotkey_name?: string;
    engine_exe?: string;
    backend?: string;
    model?: string;
    ws_port?: number;
    stream_step_ms?: number;
    stream_length_ms?: number;
    vad?: boolean;
}
export declare function ttsSpeak(preset: string, voice: string, instruct: string, speed: number, text: string, language: string): Promise<TtsSpeakResult>;
export declare function ttsPresets(): Promise<TtsPreset[]>;
export declare function ttsCapabilities(): Promise<Capabilities>;
export declare function ttsUnload(): Promise<void>;
export declare function ttsSaveWav(path: string, data: number[]): Promise<void>;
export declare function ttsDownloadEngine(backendId: string, dest: string): Promise<string>;
/** Локальный статус движка с диска (без сети). Работает мгновенно и оффлайн. */
export declare function ttsGetEngineStatus(): Promise<EngineStatusInfo>;
/**
 * Удаляет папку бэкенда движка `<dest>/<backendId>`. Папка моделей не трогается.
 * Движок предварительно выгружается (на Windows живой .exe удалить нельзя).
 */
export declare function ttsDeleteEngine(backendId: string, dest: string): Promise<DeleteEngineResult>;
export declare function ttsDownloadModel(preset: string, dest: string): Promise<{
    model: string;
    codec: string;
    voice: string;
}>;
export declare function ttsEngineBackends(): Promise<EngineBackendInfo[]>;
export declare function ttsListModels(modelsDir: string): Promise<InstalledModel[]>;
export declare function ttsListVoices(modelsDir: string): Promise<VoiceInfo[]>;
export declare function ttsAddVoice(args: {
    modelsDir: string;
    name: string;
    srcAudio: string;
    refText: string;
    avatar: string;
    denoise: boolean;
    denoiseStrength: number;
}): Promise<VoiceInfo>;
export declare function ttsDeleteVoice(modelsDir: string, id: string): Promise<void>;
export declare function ttsUpdateVoice(args: {
    modelsDir: string;
    id: string;
    name: string;
    refText: string;
    avatar: string;
    srcAudio: string;
    denoise: boolean;
    denoiseStrength: number;
}): Promise<VoiceInfo>;
export declare function ttsVoiceAvatar(modelsDir: string, id: string): Promise<number[] | null>;
export declare function ttsVoiceAudio(modelsDir: string, id: string): Promise<number[]>;
export declare function ttsVoiceTrimmedAudio(modelsDir: string, id: string, backend: string): Promise<number[]>;
export declare function ttsCheckUpdate(): Promise<CheckUpdateResult>;
export declare function ttsDefaultDirs(): Promise<DefaultDirs>;
export declare function ttsGetSettings(): Promise<TtsSettings>;
export declare function ttsSaveSettings(settings: TtsSettings): Promise<void>;
export declare function sttGetSettings(): Promise<SttSettings>;
export declare function sttSaveSettings(settings: SttSettings): Promise<void>;
export declare function sttStart(): Promise<number>;
export declare function sttStop(): Promise<void>;
export declare function sttGetStatus(): Promise<string>;
export declare function sttInjectText(text: string): Promise<void>;
/** Настройки диалогового движка (dialog_settings.json рядом с exe). */
export interface DialogSettings {
    engine_exe?: string;
    /** `haru-4b` / `haru-4b:q8_0` или путь к локальному .gguf. */
    model?: string;
    /** Папка GGUF; кнопка «Скачать модель» тянет файл с HF сюда. */
    models_dir?: string;
    port?: number;
    language?: string;
    name?: string;
    persona?: string;
    other_name?: string;
    backchannel?: string;
    voice?: string;
    seed?: number;
    speak_first?: boolean;
    max_seconds?: number;
    mic_device?: string;
}
export declare function dialogGetSettings(): Promise<DialogSettings>;
export declare function dialogSaveSettings(settings: DialogSettings): Promise<void>;
/** Скачивает движок speech.cpp (SHA-256 контроль) и возвращает путь к speech.exe. */
export declare function dialogDownloadEngine(destDir?: string): Promise<string>;
/** Скачивает GGUF Haru напрямую с Hugging Face в destDir; возвращает путь к файлу. */
export declare function dialogDownloadModel(model: string, destDir?: string): Promise<string>;
/** Локальный статус модели (диск, без сети). */
export declare function dialogModelStatus(model: string, destDir?: string): Promise<{
    models_dir: string;
    path: string;
    installed: boolean;
    size: number;
}>;
/** Запускает (или переиспользует) `speech serve`, возвращает HTTP-порт. */
export declare function dialogStart(): Promise<number>;
export declare function dialogStop(): Promise<void>;
export declare function dialogStatus(): Promise<string>;
import './web-components';
