<p align="center">
  <img src="assets/icon-256.png" alt="Icône d'Image Moz" width="128">
</p>

# Image Moz

[![CI](https://github.com/JulienCr/image-moz/actions/workflows/ci.yml/badge.svg)](https://github.com/JulienCr/image-moz/actions/workflows/ci.yml)

Visionneuse de dossiers pour Windows. Ouvrez un dossier : ses images, modèles 3D,
vidéos et sons s'affichent en grille, et la grille se met à jour dès qu'un fichier
arrive, change ou disparaît. Le besoin de départ : suivre en direct le dossier où
Blender, un script ou un agent dépose ses rendus.

L'application est en lecture seule : elle ne supprime et ne renomme aucun fichier.

## Fonctions

- Trois dispositions : grille, lignes justifiées (à la Flickr) et mosaïque bento.
- Onglets détachables, plusieurs fenêtres, session restaurée au lancement.
- Mode récursif, avec une section repliable par sous-dossier.
- Filtres par nom, par type et sur les fichiers du jour.
- Aperçu plein cadre avec zoom, ou visualiseur dans une fenêtre à part.
- Orbite autour des modèles 3D, lecture des vidéos et des sons.
- Copie vers l'Explorateur, Discord ou Claude, par `Ctrl+C` ou glisser-déposer.
- Dossiers WSL pris en charge, sondés toutes les 2 secondes.
- Onglet Scratchpads : les dossiers de travail de Claude Code, reliés à leur session.

## Formats

| Type | Formats |
|---|---|
| Images | PNG, JPEG, WebP, BMP, GIF (première image), TIFF, EXR, HDR, SVG, PSD, HEIC, HEIF, AVIF |
| Modèles 3D | GLB, glTF, OBJ, STL, 3MF, `.blend` (vignette embarquée) |
| Vidéo | MP4, MOV, WebM, MKV |
| Audio | WAV, MP3, OGG |

HEIC, AVIF, H.265 et AV1 passent par les codecs de Windows. S'il en manque un, le
message d'erreur nomme l'extension à installer depuis le Microsoft Store.

## Installer

Téléchargez `image-moz-setup-<version>.exe` depuis la
[page des versions](https://github.com/JulienCr/image-moz/releases). L'installeur
demande les droits administrateur et ajoute :

- un raccourci dans le menu Démarrer ;
- l'entrée « Ouvrir dans Image Moz » au clic droit (sous « Afficher plus
  d'options » avec Windows 11) ;
- la commande `moz` dans le `PATH`.

Les éditions N de Windows ont besoin du Media Feature Pack, sinon l'application ne
démarre pas.

## Utiliser

```powershell
moz              # ouvre le dossier courant
moz D:\rendus    # ouvre un dossier
moz rendu.png    # ouvre le dossier parent et sélectionne le fichier
```

`moz` fonctionne aussi depuis un shell WSL.

| Entrée | Action |
|---|---|
| `Espace` | aperçu plein cadre, ou lecture / pause d'un média |
| `Ctrl+Espace` | visualiseur dans une fenêtre à part |
| `1` `2` `3` | grille, lignes justifiées, bento |
| `Ctrl+molette` | taille des tuiles |
| `Ctrl+C` / `Ctrl+Alt+C` | copie les fichiers / leurs chemins |
| `P` | épingle ou désépingle |
| `Ctrl+T` / `Ctrl+W` | ouvre / ferme un onglet |
| `Ctrl+Maj+S` | onglet Scratchpads |
| `F5` | relit le dossier |

La liste complète est dans la [spécification](docs/spec.md).

## Développer

Il faut Windows et Rust avec la toolchain MSVC.

```powershell
cargo run -- D:\rendus       # lance l'application sur un dossier
cargo test                   # tests unitaires
pwsh tests\e2e\run.ps1       # tests de bout en bout, prend la main sur la souris
./installer/build.ps1        # installeur, demande Inno Setup 6
```

La CI saute neuf tests audio et AVIF que ses machines ne savent pas exécuter : lancez
`cargo test` en local avant de toucher à la lecture des médias.

- [Spécification](docs/spec.md) : comportement attendu et décisions.
- [Distribution](docs/distribution.md) : icône, installeur et publication d'une version.
- [Tests de bout en bout](tests/e2e/README.md) : prérequis et diagnostic.

Les commits suivent [Conventional Commits](https://www.conventionalcommits.org/fr/) :
release-please en déduit le numéro de version et le changelog.
