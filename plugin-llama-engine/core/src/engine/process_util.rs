//! (реэкспорт-шим) Утилиты жизненного цикла процессов движков вынесены в
//! общий крейт `engine-proc-util` (SSOT, PRP 261128_0153 A3.3: копия была
//! полным дублем SSOT, включая починенный там же баг Win32-раскладки
//! JOBOBJECT — два отсутствовавших i64-поля ужимали структуру до 128 байт
//! против 144, и SetInformationJobObject молча отказывал).
//! Все символы доступны по прежним путям: `crate::engine::process_util::*`
//! и `llama_engine_core::engine::process_util::*`.

pub use engine_proc_util::*;
