# Distribution

Sous Windows, Image Moz se distribue sous la forme d'un installeur Inno Setup 6
qui installe l'application pour tous les utilisateurs de la machine. Sous macOS,
chacun construit l'app sur son Mac : voir [macOS](#macos), à la fin.

## Prérequis

- Rust (toolchain MSVC) et `cargo`.
- Inno Setup 6 (`C:\Program Files (x86)\Inno Setup 6\ISCC.exe`).
- `cargo-about` (`cargo install cargo-about --features cli`), pour les licences
  tierces.
- ImageMagick 7 (`magick` dans le PATH), uniquement pour régénérer l'icône.

## Régénérer l'icône

La source est `assets/icon.svg`. Pour reconstruire `assets/icon.ico` (tailles
16, 20, 24, 32, 40, 48, 64 et 256) et `assets/icon-256.png` :

```powershell
./assets/build-icon.ps1
```

L'icône est intégrée à l'exe par `build.rs` (crate `winresource`), avec les
informations de version (« Image Moz »). Après un changement de l'icône,
relancer `cargo build --release`.

## Construire l'installeur

```powershell
./installer/build.ps1
```

Le script lance `cargo build --release`, puis compile `installer/image-moz.iss`
avec ISCC. La version est lue dans `Cargo.toml`. Il s'arrête à la première
erreur. Le résultat est `installer/Output/image-moz-setup-<version>.exe`
(dossier ignoré par git).

## Licences

Image Moz est sous GPL-3.0 (`LICENSE`). `build.ps1` génère
`target/THIRD-PARTY-LICENSES.txt` à partir des dépendances et des polices, et
l'installeur copie les deux fichiers à côté de l'exe.

Une dépendance dont la licence n'est pas listée dans `about.toml` fait échouer la
construction : vérifier qu'elle est compatible avec la GPL-3.0 avant de l'ajouter.

## Publier une version

release-please tient à jour une PR de release à chaque push sur `master`. Elle
porte le nouveau numéro de version (`Cargo.toml`, `Cargo.lock`) et le
`CHANGELOG.md`, déduits des commits : `fix:` donne un correctif, `feat:` une
version mineure. Ne pas changer la version à la main.

Fusionner cette PR crée le tag `v<version>` et la release GitHub, puis
`.github/workflows/release.yml` construit l'installeur et l'y attache. Si cette
construction échoue, relancer les jobs en échec depuis l'onglet Actions.

Le dépôt doit autoriser GitHub Actions à créer des PR (Settings > Actions >
General > « Allow GitHub Actions to create and approve pull requests »).

## Ce que l'installeur écrit

- L'exe et les licences dans `C:\Program Files\Image Moz` (élévation UAC demandée), un
  raccourci dans le menu Démarrer et un désinstalleur.
- Le menu contextuel « Ouvrir dans Image Moz » (avec l'icône de l'app), sous
  `HKLM\Software\Classes` :
  - `Directory\shell\ImageMoz` : clic droit sur un dossier (argument `%1`) ;
  - `Directory\Background\shell\ImageMoz` : clic droit sur le fond d'un
    dossier ouvert (argument `%V`) ;
  - `SystemFileAssociations\.<ext>\shell\ImageMoz` pour `png`, `jpg`, `jpeg`,
    `webp`, `bmp`, `gif`, `tif`, `tiff`, `exr`, `hdr`, `glb`, `gltf`, `obj`,
    `stl`, `3mf`, `blend`, `svg`, `psd`, `heic`, `heif`, `avif`,
    `mp4`, `mov`, `webm`, `mkv`, `wav`, `mp3` et `ogg` (argument `%1`).

Sous Windows 11, ces entrées apparaissent sous « Afficher plus d'options ».
L'application par défaut des images n'est pas modifiée. Si les formats
supportés changent (`src/formats.rs`), mettre à jour la liste dans
`installer/image-moz.iss`.

Image Moz utilise Windows Media Foundation. Les éditions N de Windows ne
l'incluent pas : il faut y installer le « Media Feature Pack », sinon l'app ne
démarre pas.

## Désinstaller

Via « Applications installées » de Windows, ou le désinstalleur du dossier
d'installation. Il retire l'exe, le raccourci et les clés de registre ci-dessus
(uniquement celles créées par l'installeur). La configuration
(`%APPDATA%\image-moz`) et le cache de miniatures (`%LOCALAPPDATA%\image-moz`)
de chaque utilisateur sont conservés.

## macOS

L'app n'a ni signature notariée ni téléchargement public. Il faut macOS 14 ou plus
sur Apple Silicon.

### Prérequis

- Les outils en ligne de commande de Xcode (`xcode-select --install`).
- `rustup`, avec Rust 1.92 ou plus.
- `cargo-about` (`cargo install cargo-about --features cli`).
- `librsvg` (`brew install librsvg`), pour tirer l'icône de `assets/icon.svg`.

### Construire et installer

```sh
./installer/macos/build.sh
```

Le script compile en release, assemble `Image Moz.app`, la signe localement
(`codesign -s -`) et l'installe. Il s'arrête sans rien remplacer si Image Moz
tourne, ou si `~/.local/bin/moz` appartient à un autre programme.

Il écrit :

- `target/` : la compilation, et dans `target/macos/` les licences tierces et les
  images de l'icône ;
- `/Applications/Image Moz.app`, qui remplace la version installée. L'app contient
  ses licences (`LICENSE`, `THIRD-PARTY-LICENSES.txt`, établi à partir de
  `installer/macos/about.toml`) ;
- `~/.local/bin/moz`. Ce dossier doit être dans le `PATH`.

Il enregistre ensuite l'app auprès de macOS, ce qui ajoute « Ouvrir avec » sur les
formats pris en charge et le service « Ouvrir dans Image Moz » sur les dossiers.
L'application par défaut ne change pas.

`moz` résout les liens symboliques : un dossier atteint par un lien s'ouvre sous le
nom de sa cible.

### Accès aux dossiers après une mise à jour

La signature locale change à chaque construction. macOS peut donc redemander
l'accès à Bureau, Documents et Téléchargements après une mise à jour : accepter à
nouveau.

### Désinstaller

Quitter l'app, puis supprimer :

- `/Applications/Image Moz.app` ;
- `~/.local/bin/moz` ;
- `~/Library/Application Support/image-moz` (configuration et cache de
  miniatures), pour ne rien garder ;
- `~/Library/Caches/image-moz` (vidéos et sons convertis, limité à 2 Go).
