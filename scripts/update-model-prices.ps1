<#
.SYNOPSIS
  Refreshes the model prices that are built into the app. Run it before a release.

.DESCRIPTION
  Downloads LiteLLM's public price list (MIT License) and boils it down to
  crates/usagedeck-core/assets/model-prices.json, with the same code and checks the running app
  uses for its daily refresh. A list that looks wrong is refused and the file stays as it is.

  Look at the diff afterwards (one line per model) and run the tests: they compare the Claude
  prices with figures that were checked by hand.
#>
[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$Url = 'https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json'
$Root = Split-Path -Parent $PSScriptRoot
$Out = Join-Path $Root 'crates/usagedeck-core/assets/model-prices.json'
$List = [System.IO.Path]::GetTempFileName()
try {
    Invoke-WebRequest -Uri $Url -OutFile $List -UseBasicParsing -MaximumRedirection 0
    Push-Location $Root
    try {
        cargo run --quiet -p usagedeck-core --example update_model_prices -- $List $Out
        if ($LASTEXITCODE -ne 0) { throw "the list was refused (exit code $LASTEXITCODE)" }
    } finally {
        Pop-Location
    }
} finally {
    Remove-Item -LiteralPath $List -Force
}
