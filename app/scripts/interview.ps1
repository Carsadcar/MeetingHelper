# Скрипт-интервьюер для проверки приложения: задаёт вопросы голосом Windows. Приложение слышит его как
# системный звук, то есть как собеседника (Them). Нужны наушники. Свои вопросы: -Questions файл.txt, по строке.
#   powershell -ExecutionPolicy Bypass -File app\scripts\interview.ps1
param([string]$Questions, [int]$Rate = 2)

Add-Type -AssemblyName System.Speech
$voice = New-Object System.Speech.Synthesis.SpeechSynthesizer
$russian = $voice.GetInstalledVoices() | Where-Object { $_.VoiceInfo.Culture.Name -eq 'ru-RU' } | Select-Object -First 1
if (-not $russian) {
    Write-Host 'Русский голос не установлен: Параметры Windows -> Время и язык -> Речь.' -ForegroundColor Red
    exit 1
}
$voice.SelectVoice($russian.VoiceInfo.Name)
$voice.Rate = $Rate

# Что сказать и что должно произойти в приложении.
$script = @(
    @('Здравствуйте, меня хорошо слышно?', 'короткий ответ или тишина'),
    @('Расскажите, пожалуйста, о себе.', 'ответ по резюме'),
    @('Какие проекты вы делали на микроконтроллере Е эс пэ тридцать два?', '2-3 проекта'),
    @('Приходилось ли вам работать с протоколом эм ку тэ тэ?', 'ответ «да» с примерами'),
    @('Хорошо, понятно, спасибо.', 'тишина: это не вопрос'),
    @('Чем процесс отличается от потока?', 'короткий технический ответ'),
    @('Как бы вы спроектировали ограничитель запросов для публичного сервиса?', 'ответ, возможно со схемой'),
    @('Нарисуйте схему, как работает авторизация через о аут.', 'ответ с диаграммой'),
    @('А где вы это применяли?', 'ответ с учётом прошлого вопроса'),
    @('Какие у вас вопросы к нам?', 'вопросы от твоего имени')
)
if ($Questions) {
    $script = Get-Content -LiteralPath $Questions -Encoding UTF8 | Where-Object { $_.Trim() } | ForEach-Object { , @($_, '') }
}

Write-Host 'В приложении: Ctrl+L (слушать), автоответ "когда задан вопрос".' -ForegroundColor Cyan
Write-Host 'Enter - следующий вопрос, r - повторить, q - выйти.' -ForegroundColor Cyan
$i = 0
while ($i -lt $script.Count) {
    $line, $expect = $script[$i]
    $key = Read-Host "`n[$($i + 1)/$($script.Count)] $line$(if ($expect) { "  (ожидается: $expect)" })"
    if ($key -eq 'q') { break }
    $voice.Speak($line)
    if ((Read-Host 'Enter - дальше, r - повторить') -ne 'r') { $i++ }
}
Write-Host "`nГотово. Нажми Finish в приложении и проверь .txt в Documents\Meetingly." -ForegroundColor Green
