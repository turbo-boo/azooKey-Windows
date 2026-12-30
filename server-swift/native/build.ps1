param([ValidateSet('cpu','vulkan')][string[]]$Backends = @('cpu','vulkan'))
$ErrorActionPreference = 'Stop'
$root = Join-Path $PSScriptRoot '../../target/inference'
$dest = Join-Path $PSScriptRoot '..'
$engines = @(
    @{ Name = 'hc4'; Revision = '1d50055985c521dde0d784f042b8fbc5fcd6958e'; SHA256 = '140fb8c329e4f7f36bed3de7107fde362418f546b4c72dce19cb3dc27b3d35af' },
    @{ Name = 'rwkv'; Revision = '66afb885a8ddcc0511798aec9fb5a01017941018'; SHA256 = '122fca013302ed921b7a0cc6b60e6447a6fa3b183eafa86e6959a1c7211b9443' }
)
New-Item -ItemType Directory -Force $root | Out-Null
foreach ($engine in $engines) {
    $rev = $engine.Revision
    $source = Join-Path $root "llama.cpp-$rev"
    $stamp = "$source/.extracted"
    $patched = $engine.Name -eq 'hc4' -and $Backends -contains 'vulkan'
    $version = $rev
    if ($patched) {
        $patch = Join-Path $PSScriptRoot 'hc4-vulkan.patch'
        $shaders = Get-ChildItem "$PSScriptRoot/*.comp" | Sort-Object Name
        $version = (Get-FileHash -Path (@($patch) + $shaders.FullName)).Hash -join ':'
    }
    if (-not (Test-Path $stamp) -or ($patched -and (Get-Content $stamp -Raw) -ne $version)) {
        $archive = Join-Path $root "$rev.tar.gz"
        if (-not (Test-Path $archive)) {
            Invoke-WebRequest "https://codeload.github.com/azooKey/llama.cpp/tar.gz/$rev" -OutFile $archive
        }
        if ((Get-FileHash $archive).Hash -ne $engine.SHA256) { throw "Unexpected llama.cpp archive for $rev" }
        tar -xzf $archive -C $root
        if ($LASTEXITCODE -ne 0) { throw "Cannot extract $archive" }
        if ($patched) {
            git -C $source apply --no-index $patch
            if ($LASTEXITCODE -ne 0) { throw "Cannot apply $patch" }
            Copy-Item $shaders.FullName "$source/ggml/src/ggml-vulkan/vulkan-shaders/"
        }
        Set-Content $stamp -Value $version -NoNewline
    }
    foreach ($backend in $Backends) {
        $build = Join-Path $root "$($engine.Name)-$backend"
        $vulkan = $backend -eq 'vulkan'
        cmake -S $PSScriptRoot -B $build "-DAZK_ENGINE=$($engine.Name)" "-DAZK_LLAMA_SOURCE=$source" "-DGGML_VULKAN=$vulkan" -DCMAKE_BUILD_TYPE=Release
        if ($LASTEXITCODE -ne 0) { throw "Cannot configure $build" }
        cmake --build $build --config Release --target "azk_$($engine.Name)" --parallel 4
        if ($LASTEXITCODE -ne 0) { throw "Cannot build $build" }
        cmake --install $build --config Release --prefix $dest
        if ($LASTEXITCODE -ne 0) { throw "Cannot stage $build" }
    }
}
