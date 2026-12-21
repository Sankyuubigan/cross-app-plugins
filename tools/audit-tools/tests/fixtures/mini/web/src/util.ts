// usedFn импортируется из main.ts; unusedExport — реальный сирота,
// который «спасает» только generated-бандл dist-js/index.js (он не должен спасать).

export function usedFn(): void {}

export function unusedExport(): void {}