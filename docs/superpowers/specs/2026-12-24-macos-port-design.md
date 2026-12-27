# Portage macOS

Document validé par Julien le 2026-12-24. « Décidé » marque ses choix, « proposé »
ceux de la rédaction, acceptés avec le document.

## Intention

Julien veut utiliser Image Moz tous les jours sur son Mac (Apple M3, macOS 26),
comme sous Windows : ouvrir un dossier de rendus ou un scratchpad de Claude Code
et voir les fichiers arriver.

## Objectifs

Décidé :
- La version Mac lit les vidéos et les sons avec les décodeurs de macOS. FFmpeg
  prend le relais pour les fichiers que macOS refuse.
- L'app est un `.app` construit sur le Mac de Julien.
- On l'ouvre par la commande `moz` ou par « Ouvrir avec » dans le Finder. Le
  Finder ne propose pas « Ouvrir avec » sur un dossier : le remplacement est
  décrit dans « Ouverture de l'app ».
- Deux livraisons : les images et la 3D d'abord, la vidéo et le son ensuite.

Proposé, sans objection à ce jour :
- La version Windows garde son comportement, dans le même dépôt.
- L'onglet Scratchpads lit les dossiers de Claude Code sur le Mac.
- HEIC et AVIF passent par les décodeurs de macOS.

## Hors périmètre

- `.dmg`, signature Apple, notarisation, release publique pour Mac.
- Action rapide séparée, à installer en plus de l'app.
- Mac Intel et versions de macOS antérieures à la 14.
- Portage des tests `tests/e2e` (PowerShell).

Ce qui rendrait le portage raté :
- une régression sous Windows ;
- une app Mac qui oblige à relancer une commande dans un terminal pour s'ouvrir ;
- un fichier du dossier modifié ou supprimé. L'app reste en lecture seule.

## Approches

1. **Rust partout, FFmpeg convertit. Retenue par Julien.** L'app appelle les
   frameworks d'Apple avec les crates `objc2-*`. Un MKV ou un WebM est converti
   en MP4 temporaire, lu ensuite par le même lecteur. Un seul lecteur à
   maintenir, au prix d'une attente à l'ouverture.
2. **Rust partout, FFmpeg lit en direct.** Démarrage rapide même sur un long
   WebM, mais il faut écrire la synchronisation du son, les sauts et le volume.
3. **Une couche Swift pour la partie Mac.** Appels plus simples, contre un second
   langage et une compilation plus compliquée.

## Constats mesurés

Fichiers de `tests/fixtures/media` ouverts et décodés avec AVFoundation
(`AVAssetReader`) le 2026-12-24 :

| Lus | Refusés (erreur -11828) |
|---|---|
| MP4 H.264, MOV H.265, MOV ProRes, MP4 avec rotation, MP3, WAV, OGG Vorbis | MKV H.264, MKV audio seul, WebM AV1, WebM VP9 |

Conversion avec FFmpeg 9.0.1 sur le M3, 20 s de vidéo 1080p sans son : 0,06 s
pour un MKV H.264 recopié sans réencodage, 3 s pour un WebM VP9 réencodé en
H.264 par `h264_videotoolbox`.

Essais jetables du 2026-12-24, macOS 26.5.2 :

- Avec winit 0.30.13, l'événement d'ouverture arrive à froid (avant la création de
  l'interface) comme à chaud, dans un seul processus. `é` y est décomposé.
- `AVPlayer` marche depuis un autre fil si la boucle du fil principal tourne ; sans
  elle, il ne charge rien. Les tests du lecteur demandent donc leur propre lanceur.
- `AVPlayerItemVideoOutput` ne tourne pas les images d'une vidéo pivotée.
- `AVAssetImageGenerator` et `AVAssetReader` marchent sans cette boucle.

Non vérifié : la compilation du projet sur Mac et le rendu 3D par wgpu. L'app
demande Rust 1.92, le Mac a la 1.90.

## Structure du code (proposé)

Les modules liés au système gardent leur nom et leur interface publique. Chacun
devient un dossier avec un fichier par système et un `mod.rs` qui choisit :

| Module | Windows (code actuel) | macOS |
|---|---|---|
| `platform` | Win32 | AppKit |
| `instance` | mutex et pipe nommé | événements d'ouverture de macOS |
| `wic`, renommé `system_image` | WIC | ImageIO |
| `media` | Media Foundation | AVFoundation, puis FFmpeg |

- Ce qui ne dépend pas du système reste commun : `Status`, `Phase`, `Volume`, le
  calcul et le dessin de la forme d'onde, la détection HEIC/AVIF par l'en-tête.
- `windows`, `windows-core` et `winresource` deviennent des dépendances de la
  seule cible Windows. Les crates `objc2-*` sont celles de la cible macOS.
- Trois autres fichiers ont du code Windows à isoler : `watcher.rs` (lecteurs
  réseau, par `WNetGetConnectionW`), `scratchpads.rs` (sources et WSL) et
  `ui/theme.rs` (police de symboles).
- Ailleurs, pas de `cfg` par système, sauf pour les libellés et les raccourcis,
  regroupés dans un même module.
- Le déplacement du code Windows se fait dans un commit à part, sans changement
  de comportement.

## Étape 1 : images, 3D et onglets

### Fenêtres et souris

- Les fonctions de `platform` appelées par `app.rs` ont toutes un équivalent :
  fenêtre au premier plan, fenêtre sous le curseur, position du curseur, état du
  bouton, zones de travail des écrans, échelle.
- Les coordonnées globales de macOS sont en points, avec l'origine en bas à
  gauche dans AppKit. `platform` les convertit vers un repère unique, origine en
  haut à gauche de l'écran principal.
- Avec deux écrans d'échelles différentes, multiplier des points par l'échelle de
  chaque écran produit des zones qui se chevauchent. Sur Mac, le repère commun de
  `app.rs` et `geometry.rs` est donc le point, pas le pixel physique. La façon de
  l'introduire est laissée à l'implémentation ; Windows garde ses pixels.
- AppKit ne s'appelle que depuis le fil principal. `raise_window` est appelé
  depuis d'autres fils : la version Mac renvoie l'appel vers le fil principal.
- Fermer la dernière fenêtre quitte l'app, comme sous Windows.

### Presse-papier et glisser vers l'extérieur

- `Cmd+C` place les fichiers et l'image focus en PNG. Coller donne le fichier dans
  le Finder et l'image dans Discord ou Claude. `Cmd+Option+C` copie les chemins.
- Glisser une tuile donne une copie du fichier d'origine, jamais un déplacement.
- Sous Windows, le glisser bloque jusqu'au relâchement. Sur Mac il rend la main
  tout de suite : `dragged_out` se met à jour à la fin réelle du glisser.
- « Afficher dans le Finder » sélectionne le fichier. « Ouvrir » lance l'app par
  défaut.

### Ouverture de l'app

- `moz [chemin]` est un script qui appelle `open -a "Image Moz"` avec un chemin
  absolu, le dossier courant par défaut. Il rend la main tout de suite.
- `moz` et « Ouvrir avec » arrivent ainsi par le même chemin : un événement
  d'ouverture que macOS envoie à l'app, déjà lancée ou non. macOS garantit
  l'instance unique ; aucun canal maison n'est nécessaire.
- L'app écoute l'événement Apple d'ouverture (`aevt`/`odoc`) et remet les chemins à
  `Primary`, comme le fait le pipe sous Windows. Elle ne remplace pas le délégué
  AppKit : winit 0.30.13 a le sien et s'arrête s'il ne le retrouve pas.
- Le même dossier peut arriver avec des accents composés ou décomposés. Les clés
  de chemin et le filtre par nom les traitent comme identiques.
- Au démarrage à froid, le chemin reçu s'ouvre en plus de la session restaurée,
  comme un argument de ligne de commande sous Windows.
- Plusieurs éléments ouverts ensemble donnent un onglet par dossier distinct. Un
  fichier ouvre son dossier parent ; s'il y en a plusieurs du même dossier, le
  dernier reçu est sélectionné.
- **Dossiers dans le Finder** (décidé) : l'app déclare
  un service macOS, « Ouvrir dans Image Moz », dans son `Info.plist`. Il apparaît
  au clic droit sur un dossier, dans le menu ou sous « Services », et s'installe
  avec l'app. Déposer un dossier sur l'icône du Dock marche aussi.
- `Info.plist` déclare les dossiers et les formats de `src/formats.rs`, avec un
  rang qui ne prend jamais la place de l'app par défaut. Un test vérifie que la
  liste suit celle de `formats.rs`.

### Construction et installation

- `installer/macos/build.sh` compile en release, fabrique `Image Moz.app` (icône
  `.icns` tirée de `assets/icon-256.png` ou du SVG, `Info.plist`, licences), le
  signe localement (`codesign -s -`), le copie dans `/Applications` et installe
  `moz` dans `~/.local/bin`.
- Une app déjà installée est remplacée. Si elle tourne, le script s'arrête et le
  dit.
- Une signature locale change à chaque construction : macOS peut redemander
  l'accès à Bureau, Documents et Téléchargements après une mise à jour. Accepté.

### Formats, polices et cache

- HEIC, HEIF et AVIF sont décodés par ImageIO, orientation appliquée, couleurs
  converties en sRGB.
- Les symboles absents des polices embarquées viennent de
  `/System/Library/Fonts/Apple Symbols.ttf`.
- `folder_key` et les clés du cache de vignettes ignorent la casse. C'est juste
  sur le volume par défaut d'un Mac, faux sur un volume sensible à la casse, où
  deux dossiers `A` et `a` partageraient leurs réglages. Accepté.

### Modèles 3D au trackpad

Aujourd'hui, seul le bouton du milieu fait tourner un modèle, et un trackpad n'en
a pas. Sur Mac, glisser avec le bouton gauche fait tourner et `Maj` + glisser
déplace. Le bouton du milieu garde son rôle. Windows ne change pas.

### Scratchpads

- Dossiers lus : `/private/tmp/claude-<uid>`, avec l'uid de l'utilisateur
  courant. Sessions : `~/.claude/projects`, ou `CLAUDE_CONFIG_DIR` si elle est
  définie.
- Le choix de source et la colonne Windows/WSL n'apparaissent pas sur Mac. Le
  réglage enregistré n'est ni lu ni effacé.

### Surveillance des dossiers

- macOS signale les changements avec le chemin réel (`/private/tmp` pour `/tmp`).
  L'app les ramène au chemin ouvert dans l'onglet.
- Un fichier réécrit peut être signalé comme supprimé. S'il existe toujours, c'est
  une modification.

### Raccourcis et libellés

`Cmd` remplace `Ctrl`, sauf quand macOS réserve la combinaison :

| Action | Windows | macOS |
|---|---|---|
| Onglet suivant / précédent | `Ctrl+Tab` / `Ctrl+Maj+Tab` | identique (`Cmd+Tab` change d'app) |
| Visualiseur détaché | `Ctrl+Espace` | `Cmd+Entrée` (changé le 2026-12-27 : `Option+Espace` est souvent pris par un lanceur) |
| Rescan | `F5` | `F5` et `Cmd+R` |

Les libellés affichés suivent le système : « Cmd+T », « Finder », et
« clic droit sur un dossier dans le Finder › Ouvrir dans Image Moz » sur l'écran
vide.

### Vidéos et sons en attendant l'étape 2

Ils apparaissent dans la grille avec leur nom et leur badge. La vignette et
l'aperçu disent « Lecture pas encore disponible sur Mac ». Copier, glisser et
« Ouvrir » fonctionnent.

### Critères d'acceptation

- `moz ~/un/dossier`, « Ouvrir avec » sur une image et le clic droit sur un
  dossier fonctionnent, app fermée puis déjà ouverte.
- Un fichier ajouté, remplacé ou supprimé se voit dans la grille sans action.
- Un modèle GLB s'affiche en vignette et tourne dans l'aperçu, au trackpad.
- Copier et glisser sont essayés vers le Finder et Discord.
- Un onglet se détache, puis revient dans une autre fenêtre, sur un écran et sur
  deux écrans d'échelles différentes si un second écran est disponible.
- Les scratchpads non vides liés à une session apparaissent ; les autres viennent
  avec le menu « Avancé », comme sous Windows.
- `cargo test` passe sur Mac, la CI Windows reste verte.

## Étape 2 : vidéo et son

### Lecture par macOS

- `media::player::Player` garde son interface (`open`, `status`, `take_frame`,
  `play`, `pause`, `toggle`, `seek`, `set_volume`, `set_target_size`). `AVPlayer` lit le fichier, une
  `AVPlayerItemVideoOutput` fournit les images.
- Le comportement est celui de `docs/spec.md` §17 : image prise à 10 % de la durée
  et 3 s au plus, forme d'onde du fichier entier, rotation appliquée, quatre
  vidéos décodées en même temps au plus.
- Un fichier ouvert peut être réécrit, renommé ou supprimé pendant la lecture.
- ProRes est lu sur Mac, alors que Windows le refuse. Aucun travail à prévoir.

### Repli sur FFmpeg

- Le repli dépend du résultat, pas de l'extension : macOS essaie d'abord, FFmpeg
  prend la suite s'il refuse. MKV et WebM vont droit à FFmpeg, macOS les refusant
  toujours.
- FFmpeg n'est pas embarqué. L'app cherche `ffmpeg` et `ffprobe` dans
  `/opt/homebrew/bin`, `/usr/local/bin`, puis `PATH`. Une app lancée depuis le
  Finder ne reçoit pas le `PATH` du terminal.
- S'il manque, la vignette et l'aperçu affichent : « Format non lu par macOS.
  Installez FFmpeg : `brew install ffmpeg` ».
- **Grille** : FFmpeg extrait une image ou le son, `ffprobe` donne la durée et les
  dimensions. Aucune conversion n'a lieu tant que l'aperçu n'est pas ouvert.
- **Aperçu** : les flux que macOS sait lire (H.264, H.265, AAC, MP3) sont recopiés.
  Les autres deviennent H.264 par `h264_videotoolbox` et AAC. Seuls le premier
  flux vidéo et le premier flux audio sont gardés.
- Pendant la conversion, l'aperçu montre la vignette et « Conversion… 42 % ».
  Fermer l'aperçu ou passer au fichier suivant arrête FFmpeg et supprime le
  fichier incomplet.
- Les fichiers convertis vont dans le dossier de cache de l'app, jamais à côté de
  l'original. La clé reprend chemin, taille et date de modification. Au-delà de
  2 Go, les moins récemment lus partent.
- Copier et glisser donnent toujours le fichier d'origine.

### Critères d'acceptation

- Chaque fichier de `tests/fixtures/media` a une vignette et se lit, avec le son
  quand il en a un.
- Sans FFmpeg, MKV et WebM affichent le message d'installation, le reste
  fonctionne.
- Changer de fichier pendant une conversion ne laisse ni processus `ffmpeg` ni
  fichier incomplet.
- Un saut en pause affiche la nouvelle image. Le défaut correspondant sous
  Windows (issue #7) n'est pas traité ici.

## Tests et CI (proposé)

- Les tests existants valent pour les deux systèmes. Ceux qui portent sur WSL, le
  pipe ou les codecs Windows restent réservés à Windows.
- Un job `macos-latest` lance `cargo test` et `clippy` à chaque PR. Il ne publie
  rien. Les tests qui demandent un écran, un GPU ou une sortie audio absents du
  runner sont exclus par leur nom, comme sous Windows.
- Presse-papier, glisser, « Ouvrir avec » et fenêtres se vérifient à la main sur
  le Mac, avec la liste de chaque étape.

## Ordre de vérification

L'étape 1 commence par lever les trois inconnues, avant tout autre travail :

1. mettre Rust à jour et compiler avec le code propre à Windows isolé et des modules Mac vides ;
2. afficher un modèle 3D ;
3. recevoir un dossier dans l'app elle-même, par `open -a` et par le service du
   Finder, à froid puis à chaud.

Si l'une échoue, on revient vers Julien avant de continuer.

## Laissé à l'implémentation

- Le découpage exact des fichiers et le choix des crates `objc2-*`.
- Les réglages d'encodage de FFmpeg.
- L'introduction du repère en points dans `app.rs` et `geometry.rs`.

`docs/spec.md`, `docs/distribution.md` et le README sont mis à jour à chaque étape
avec ce qui change.
