# image-moz — spécification

Visionneuse d'images de bureau pour Windows et macOS : elle affiche le contenu d'un
dossier en grille et se met à jour dès qu'un fichier y apparaît, change ou
disparaît. Cas d'usage d'origine : suivre en direct un dossier où un outil
(Blender, un script, un agent) dépose des rendus, par exemple
`C:\Users\julie\AppData\Local\Temp\claude\…\scratchpad`.

Décisions issues d'un grilling en trois rounds (2026-10-29). Le texte décrit la
version Windows ; les écarts sur Mac sont au §18.

## 1. Socle

| Sujet | Décision |
|---|---|
| Langage / GUI | Rust, `egui` / `eframe` |
| Cible | exe Windows natif, toolchain `stable-x86_64-pc-windows-msvc` (cargo 1.92) |
| Emplacement | `D:\dev\image-moz`, build et run avec `cargo.exe` côté Windows (pas depuis WSL) |
| Git | dépôt local, pas de remote pour l'instant |
| Langue | code, identifiants et commentaires en anglais ; libellés d'interface en français |

## 2. Dossier source

- Trois façons de choisir le dossier : argument en ligne de commande
  (`image-moz.exe <dossier>`), glisser-déposer d'un dossier sur la fenêtre,
  bouton « Ouvrir » (sélecteur natif). Chacune ouvre un onglet (§13).
- La session (fenêtres et onglets) est mémorisée et restaurée au lancement (§13).
- **Sous-dossiers** : un toggle « Récursif » dans la barre d'outils, désactivé
  par défaut.
  - En mode récursif, l'affichage est **découpé en sections**, une par dossier,
    chacune avec un en-tête (chemin relatif).
  - Ordre des sections : le dossier racine d'abord, puis les sous-dossiers
    selon le tri courant (en tri par date, un sous-dossier remonte quand il
    reçoit une image).
  - Une section se replie au clic sur son en-tête ; l'état replié est
    mémorisé par dossier.
- **Lecture progressive** : à la première lecture d'un dossier, les images
  s'affichent à mesure qu'elles sont trouvées. La barre d'état dit
  « Analyse en cours… » tant que la lecture dure.
- **Dossiers ignorés** : le mode récursif n'entre pas dans les dossiers dont le
  nom correspond à un motif, et leurs changements sont sans effet.
  - La liste vaut pour tous les dossiers ouverts. `*` est le seul joker, la casse
    est ignorée. `chrome-*` vise ce nom à toute profondeur ; `profiles/chrome-*`
    exige en plus que le dossier parent s'appelle `profiles`.
  - Le dossier ouvert n'est jamais ignoré lui-même.
  - Bouton « Ignorés » (actif en mode récursif) : retirer un motif, ou en
    ajouter un avec `Entrée`.
  - Clic droit sur un en-tête de section : « Ignorer « … » » propose le dossier
    avec son parent et, si le nom finit par un suffixe après `-` ou `_`, sa
    famille (`profiles/chrome-*`, `chrome-*`).

## 3. Formats

PNG, JPEG, WebP, BMP, GIF (première frame seulement), TIFF, EXR, HDR, SVG, PSD,
HEIC, HEIF, AVIF.
Modèles 3D : GLB, glTF, OBJ, STL, 3MF, `.blend` (§15).
Vidéo : MP4, MOV, WebM, MKV. Audio : WAV, MP3, OGG (§17).

- Une image est décodée d'après son contenu, pas son extension (un WebP nommé
  `.png` s'affiche).
- SVG : rendu avec un grand côté ramené entre 1024 et 2048 px. PSD : image
  composite. HEIC, HEIF, AVIF : codecs Windows ; s'il en manque un, l'erreur
  nomme l'extension à installer depuis le Microsoft Store.
- EXR / HDR : tone-mapping **ACES** fixe, exposition 0, sortie sRGB. Aucun
  réglage dans l'interface.
- EXR multicouche (Blender) ou multi-part : on affiche les canaux `R,G,B[,A]`
  simples, sinon la passe `Composite.Combined`, sinon une passe `*.Combined`,
  sinon la première couche ayant R, G, B, sinon un seul canal (`Y`, ou le
  premier, p. ex. la profondeur) en niveaux de gris, avec le même tone-mapping.
- Un fichier illisible ou partiellement écrit ne fait pas planter l'app : la
  tuile affiche un état d'erreur et est retentée au prochain événement de
  modification.

## 4. Surveillance du dossier

- Événements gérés : création, modification (fichier réécrit sous le même
  nom), suppression, renommage.
- **Debounce** des écritures : on n'affiche un fichier qu'une fois son écriture
  stabilisée, pour ne pas décoder un PNG à moitié écrit.
- Modification → la miniature est régénérée (le cache est invalidé).
- Suppression → la tuile disparaît.
- Arrivée d'une nouvelle image : **surlignage bref** de la tuile. La position
  de scroll ne bouge pas, sauf si la vue était déjà tout en haut (elle y reste
  et la nouveauté est visible).
- `F5` force un rescan complet.
- Les dossiers WSL (`\\wsl.localhost\`, `\\wsl$\`, ou un lecteur réseau qui y
  pointe) n'émettent aucune notification Windows : ils sont sondés toutes les 2 s.

## 5. Tri

Plus récent d'abord (date de modification) par défaut. Menu pour changer :
nom, date (dans les deux sens). Le tri s'applique à l'intérieur de chaque
section.

## 6. Layouts

Trois modes, changés par la barre d'outils ou les touches `1` / `2` / `3` :

1. **Grille uniforme** — tuiles carrées, image ajustée dedans.
2. **Justified (Flickr)** — rangées de hauteur égale, largeur proportionnelle
   au ratio, chaque rangée remplit la largeur de la fenêtre.
3. **Bento / Mosaic** — mosaïque de tuiles de tailles variées.
   - Motif : une tuile 2×2, puis des tuiles 2×1 ou 1×2 choisies selon le ratio
     de l'image (paysage → 2×1, portrait → 1×2), motif répété.
   - **Ce qui est mis en avant** se choisit dans un menu : les plus récentes,
     les épinglées, ou les plus grandes résolutions.
   - Épingler / désépingler l'image sélectionnée : touche `P`. Les épingles sont
     mémorisées **par dossier** dans la config de l'app ; une épingle dont le
     fichier n'existe plus est ignorée.
   - En mode sections, le motif repart à chaque en-tête : chaque section a sa
     propre tuile 2×2.

### Taille

- Un seul réglage : une **taille cible en pixels**, que chaque layout interprète
  (côté de tuile en grille, hauteur de rangée en justified, taille de cellule
  de base en bento).
- Slider dans la barre d'outils ; raccourcis `Ctrl+molette`, `Ctrl+=` /
  `Ctrl+-` (et `Ctrl++`).
- Valeur mémorisée.

### Fenêtre

Redimensionnable ; le layout se recalcule à chaque changement de largeur. Seules
les tuiles visibles sont dessinées et chargées (virtualisation), le dossier
pouvant contenir des milliers d'images.

## 7. Infos affichées

Rien sur les tuiles. Au survol : nom, dimensions, poids du fichier, dates de
modification et de création (et chemin relatif en mode récursif). Une barre
d'état en bas affiche la même chose pour l'image survolée ou sélectionnée, plus
le nombre d'images et la sélection. La bannière de l'aperçu plein cadre reprend
les deux dates.

Les dates sont relatives quand elles sont récentes : `aujourd'hui 14:32`,
`hier 09:10`, sinon `12 nov. 2026 14:32` (heure locale, jours calendaires).

### Filtres

Le champ de la barre d'outils filtre sur le nom. Une rangée de puces sous la
barre d'outils ajoute des filtres rapides : « Aujourd'hui » (fichiers modifiés
ou créés depuis 8 h ; la journée va de 8 h à 8 h) et un type par extension présente (`JPEG` compte comme
`JPG`, `TIFF` comme `TIF`), à sélection multiple. Les types sélectionnés
s'additionnent entre eux ; nom, « Aujourd'hui » et types se combinent en ET. Les
nombres portent sur tout le dossier, pas sur le résultat du filtre. Les types
sont masqués quand le dossier n'en contient qu'un. Les filtres sont propres à
l'onglet et ne sont pas conservés. Le compteur de la barre d'état
(`17 / 48 images (filtre)`) et l'état « Aucun fichier ne correspond » en tiennent
compte.

## 8. Sélection et clavier

| Entrée | Action |
|---|---|
| clic | sélectionne une image |
| `Ctrl+clic` / `Shift+clic` | ajoute / étend la sélection |
| flèches | déplacent la sélection (dans la géométrie du layout courant) |
| double-clic | ouvre l'image dans l'application Windows par défaut |
| clic droit | menu : « Afficher dans l'Explorateur » (`explorer /select,`) |
| `Ctrl+C` | copie **les fichiers** sélectionnés (format fichier, collable dans l'Explorateur) **et** le **bitmap** de l'image focus (collable dans Discord, Claude, etc.), sur le même presse-papier |
| `Ctrl+Alt+C` | copie le ou les chemins absolus, un par ligne |
| `Espace` | aperçu plein cadre (lecture d'un média, §17) |
| `Ctrl+Espace` (Mac : `Cmd+Entrée`) | visualiseur dans une fenêtre à part (§9) |
| glisser une tuile | copie le fichier original (ou la sélection si la tuile en fait partie) vers une autre application |
| `P` | épingle / désépingle |
| `1` `2` `3` | grille / justified / bento |
| `F5` | rescan |

L'app est en **lecture seule** : aucune suppression, aucun renommage.

## 9. Aperçu plein cadre

- `Espace` ouvre l'image focus en plein cadre dans la fenêtre, décodée depuis
  l'original (pas la miniature).
- Flèches gauche / droite : image précédente / suivante ; `Échap` ou `Espace`
  ferme.
- Ajusté à la fenêtre à l'ouverture ; molette = zoom centré sur le curseur ;
  glisser = déplacement ; `0` = revenir à l'ajustement.
- Ctrl+C / Ctrl+Alt+C fonctionnent aussi dans l'aperçu.
- Glisser le nom du fichier, dans la bannière, copie le fichier vers une autre
  application.

### Visualiseur détaché

- `Ctrl+Espace` (sur Mac, `Cmd+Entrée` ; depuis la grille ou l'aperçu) ouvre l'image dans une nouvelle
  fenêtre, indépendante, avec les commandes de l'aperçu ; `Échap` ou `Espace` la
  ferme.
- Ses flèches parcourent la liste de la grille telle qu'elle était à l'ouverture.
  Un fichier réécrit est rechargé, un fichier supprimé est signalé puis sauté.
- Elle s'ouvre là où était le dernier visualiseur utilisé, en cascade si la place
  est prise. Elle reste ouverte quand la grille se ferme et n'est pas restaurée
  au lancement.

## 10. Cache des miniatures

- Miniatures de **512 px** sur le grand côté, décodées dans des threads de
  fond, jamais sur le thread UI.
- Cache disque sous `%LOCALAPPDATA%\image-moz\thumbs`. Clé : chemin absolu +
  date de modification + taille du fichier.
- Plafond **1 Go** ; au démarrage, purge des entrées les moins récemment
  utilisées jusqu'à repasser sous le plafond.

## 11. Configuration persistée

Fichier de config (`%APPDATA%\image-moz\`) : session (fenêtres, onglets,
onglet actif, position et taille des fenêtres), layout, taille, règle Bento, volume,
dossiers ignorés (§2), position du visualiseur détaché (§9), réglages et onglets de l'onglet Scratchpads (§16), et par dossier : épingles, sections repliées, toggle récursif et tri.

L'ancien champ `last_folder` est lu une fois (migration) : il devient l'unique
onglet de la session si aucune session n'est enregistrée.

## 12. Hors périmètre (v1)

- Actions destructives (suppression, renommage, déplacement).
- Réglage d'exposition HDR.
- GIF animés (première frame seulement).
- Remote git.
- Entrée dans le menu contextuel principal de Windows 11 (`IExplorerCommand`
  + paquet MSIX signé) : seule l'entrée classique est fournie.

## 13. Onglets et fenêtres

Décisions issues d'un grilling (2026-11-07).

### Onglets

- Chaque onglet affiche un dossier, avec sa propre bibliothèque, son watcher,
  son scroll, sa sélection et son aperçu plein cadre.
- Barre d'onglets au-dessus de la barre d'outils. Libellé : nom du dossier,
  chemin complet au survol. Fermeture par `×` ou clic milieu.
- `Ctrl+T` : sélecteur de dossier, résultat dans un nouvel onglet. `Ctrl+W` :
  ferme l'onglet actif. `Ctrl+Tab` / `Ctrl+Shift+Tab` : onglet suivant /
  précédent.
- Bouton « Ouvrir », glisser-déposer d'un dossier et ligne de commande ouvrent
  **un nouvel onglet**.
- Un dossier déjà ouvert (comparaison via la clé de dossier, insensible à la
  casse) **active l'onglet existant**, quelle que soit sa fenêtre, au lieu d'en
  créer un second.
- Ouvrir un **fichier image** (ligne de commande, menu contextuel) ouvre son
  dossier parent et sélectionne cette image, en la faisant défiler à l'écran.
- Fermer le dernier onglet de la dernière fenêtre laisse la fenêtre ouverte, vide.

### Réglages

- **Par dossier** (mémorisés dans la config) : toggle « Récursif » et tri,
  en plus des épingles et des sections repliées. Un dossier jamais vu prend
  les valeurs par défaut (non récursif, date ↓).
- **Globaux** : layout, taille, règle Bento.

### Onglets en arrière-plan

- Ils restent surveillés : le watcher tourne, les changements sont appliqués à
  leur bibliothèque.
- L'onglet affiche un badge `(n)` du nombre d'images arrivées depuis sa
  dernière activation ; le compteur repart à zéro quand on l'active.
- Les miniatures ne sont demandées que pour l'onglet visible de chaque fenêtre.
  Un seul pool de décodage et un seul cache disque servent tous les onglets.

### Fenêtres multiples

- Glisser un onglet hors de toute barre d'onglets et le relâcher le **détache**
  dans une nouvelle fenêtre, ouverte sous le curseur.
- Le relâcher sur la barre d'onglets d'une autre fenêtre l'y **déplace**, à la
  position du curseur ; c'est ainsi qu'on fusionne deux fenêtres. Sur sa propre
  barre, le glisser **réordonne** les onglets.
- Une fenêtre dont le dernier onglet part se ferme. L'app se termine quand la
  dernière fenêtre est fermée.
- Toutes les fenêtres vivent dans le même processus.

### Instance unique

- Un seul processus Image Moz par session utilisateur. Un second lancement
  transmet son argument au processus existant puis se termine.
- Le chemin reçu s'ouvre dans un nouvel onglet de la **dernière fenêtre
  active**, qui passe au premier plan.

### Session

L'onglet Scratchpads (§16) est restauré comme les autres. Un onglet ouvert depuis
un scratchpad n'est rouvert que si son dossier existe encore ; pour un dossier WSL,
seulement si la distribution tourne déjà (aucune distribution n'est démarrée, rien
ne bloque le lancement). Sinon il est ignoré sans message.

- Au lancement sans argument, toutes les fenêtres et tous les onglets de la
  dernière session sont restaurés, avec l'onglet actif, la position et la
  taille de chaque fenêtre. Un dossier disparu entre-temps est ignoré.
- Au lancement avec un argument, la session est restaurée puis le chemin
  s'ouvre comme décrit plus haut.

## 14. Distribution

- **Nom affiché** : « Image Moz » (titre de fenêtre, menu Démarrer, installeur,
  menu contextuel). L'exécutable reste `image-moz.exe`.
- **Icône** : mosaïque Bento (une grande tuile, deux petites), lisible à 16 px.
  Source SVG versionnée, `.ico` multi-tailles (16, 20, 24, 32, 40, 48, 64, 256)
  intégré à l'exe et utilisé comme icône de fenêtre.
- **Installeur** : Inno Setup 6, installation **pour toute la machine**
  (`Program Files\Image Moz`, élévation UAC), raccourci dans le menu Démarrer,
  désinstalleur. La désinstallation retire l'exe et les clés de registre, et
  laisse la config et le cache de miniatures de chaque utilisateur.
- **Menu contextuel** « Ouvrir dans Image Moz », entrée classique sous
  `HKLM\Software\Classes` (visible sous « Afficher plus d'options » sur
  Windows 11), avec l'icône de l'app :
  - clic droit sur un dossier (`Directory\shell`) ;
  - clic droit sur le fond d'un dossier ouvert (`Directory\Background\shell`,
    argument `%V`) ;
  - clic droit sur une image d'un format supporté
    (`SystemFileAssociations\<ext>\shell`, une clé par extension) : sans
    toucher à l'application par défaut des images.

## 15. Modèles 3D

Décisions issues d'un grilling en deux rounds (2026-11-11).

### Formats et sources d'image

| Format | Source de l'image | Orbite |
|---|---|---|
| GLB, glTF | rendu GPU | oui |
| OBJ (+ `.mtl`) | rendu GPU | oui |
| STL, 3MF | rendu GPU | oui |
| `.blend` | vignette embarquée dans le fichier, lue en Rust | non |

- `.blend` : pas de dépendance à Blender. Sans vignette embarquée, la tuile
  affiche « pas d'aperçu ». L'aperçu plein cadre agrandit la vignette.
- Version de Blender de référence : 5.3 (Steam).

### Rendu

- **GPU via wgpu.** Les vignettes ont leur **propre device**, indépendant de
  la fenêtre ; l'orbite dessine avec le device d'eframe.
- Sans adaptateur matériel (bureau à distance, VM), repli sur l'adaptateur
  logiciel (WARP).
- Apparence : couleur de base + texture principale des matériaux. Ni normal
  maps, ni métal-rugosité, ni transparence.
- Vignette à fond transparent ; un modèle animé ou riggé est rendu dans sa
  pose de repos.
- Caméra : la première caméra de la scène du fichier si elle existe, sinon
  vue 3/4 auto-cadrée sur la boîte englobante.
- Axe vertical sans caméra : glTF et OBJ en Y-up, STL et 3MF en Z-up.

### Grille et barre d'état

- Badge de format (`GLB`, `OBJ`, `STL`, `3MF`, `BLEND`…) sur la tuile.
- La barre d'état affiche le nombre de triangles à la place des dimensions
  (rien pour un `.blend`).

### Aperçu plein cadre d'un modèle

| Entrée | Action |
|---|---|
| glisser bouton du milieu | orbite |
| `Maj` + glisser bouton du milieu | déplacement |
| molette | rapprocher / éloigner |
| `0` | retour à la caméra de départ |
| `U` | bascule l'axe vertical Y / Z, pour la session |

Flèches, `Échap`, `Espace`, `Ctrl+C` (bitmap de la vue courante) et
`Ctrl+Alt+C` gardent leur rôle du §9.

### Cache

La clé reste celle du §10 (fichier principal seul). Une annexe modifiée seule
(`.bin`, `.mtl`, texture) laisse la vignette périmée jusqu'à `F5` ou la
réécriture du modèle : limite assumée.

### Livraison

Une seule branche pour l'ensemble.

## 16. Onglet Scratchpads

Onglet intégré qui liste les dossiers scratchpad de Claude Code de la machine,
reliés à leur session.

- **Ouverture** : bouton de la barre d'outils ou `Ctrl+Maj+S`. Un seul onglet de
  ce type : s'il existe déjà (dans n'importe quelle fenêtre), il est activé.
  Il est enregistré dans la session et rouvert au lancement, avec une marque
  Claude dans l'onglet ; sa liste se relit alors à son premier affichage.
- **Sources** : Windows (`%TEMP%\claude`) et WSL (distributions en cours
  d'exécution, via `\\wsl.localhost\<distro>\tmp\claude-*`). Sans WSL, seule la
  partie Windows est listée, sans message. Les deux dispositions de dossier sont
  lues : `s\<12 chiffres>\scratchpad` et `<hash ou slug>\<uuid de session>\scratchpad`.
- **Lien avec la session** : `~/.claude/projects/<projet>/<uuid>.jsonl`. Pour
  l'ancienne disposition, le dossier porte l'id de session. Pour la nouvelle,
  l'id à 12 chiffres est cherché dans le début des fichiers jsonl (plus récents
  d'abord). Le nom affiché est le titre manuel, sinon le titre automatique,
  sinon le nom du projet (dernier segment du `cwd`) ; sans session, l'id du
  dossier.
- **Lignes** : triées par date de modification décroissante, avec la pastille
  d'origine (Windows ou WSL). Clic : ouvre le dossier `scratchpad` dans un onglet
  normal, en mode récursif, ou active l'onglet déjà ouvert. Cet onglet porte le
  nom de la session (même résolution que la liste) et la marque Claude ; le
  chemin complet reste affiché au survol. Le nom est mémorisé dans la config
  (`scratchpad_tabs`), donc juste dès la restauration, puis mis à jour à chaque
  lecture de la liste. Clic droit :
  « Copier le chemin », « Ouvrir dans l'Explorateur ».
- **Barre d'en-tête** : « Rafraîchir » (aussi `F5`) et menu « Avancé » : afficher
  les scratchpads vides, afficher les dossiers sans session identifiée, source
  (Windows et WSL, Windows seulement, WSL seulement). Ces trois réglages sont
  mémorisés dans la config (`scratchpads`). Par défaut, les dossiers vides et
  sans session sont masqués.
- **Lecture** : à l'ouverture de l'onglet, au retour du focus sur la fenêtre et
  sur « Rafraîchir ». Pas de surveillance continue. Tout se fait hors du fil de
  l'interface (« Chargement… » le temps de la première lecture).
- **Cache** : `scratchpad-index.json`, à côté de `config.json`. Par fichier jsonl,
  il retient les ids de scratchpad trouvés, les titres et le `cwd`, et n'est
  invalidé que si la date de modification ou la taille du fichier change. Seuls
  les jsonl qui portent un scratchpad affiché sont lus en entier (ligne à ligne).

## 17. Vidéo et audio

Décisions du 2026-12-19.

### Formats

| Type | Conteneurs | Codecs |
|---|---|---|
| Vidéo | MP4, MOV, WebM, MKV | H.264, H.265, AV1 |
| Audio | WAV, MP3, OGG | ceux de Windows (PCM, MP3, Vorbis, Opus) |

- Sous Windows, décodage par **Windows Media Foundation**, sans FFmpeg embarqué
  (sur Mac, voir §18). Les autres
  codecs que Windows sait lire dans ces conteneurs (VP9, par exemple) passent
  aussi.
- H.265 et AV1 demandent une extension du Microsoft Store. S'il en manque une,
  l'erreur la nomme, comme pour HEIC (§3).
- ProRes n'est pas lu : Windows n'a pas de décodeur.
- Un fichier ouvert reste modifiable : un outil peut le réécrire, le renommer ou
  le supprimer pendant la lecture.

### Grille et barre d'état

- Vidéo : une image prise à 10 % de la durée, 3 s au plus.
- Audio : la forme d'onde du fichier entier.
- Quatre vidéos au plus sont décodées en même temps ; les autres fichiers passent
  devant celles qui attendent. Mesuré sur 24 vidéos 4K et 32 cœurs : 1,4 Go de
  mémoire en pointe, contre 10 Go sans cette limite ni le mode faible latence.
- Badge de format avec la durée (`MP4 · 0:42`). La barre d'état et l'info-bulle
  ajoutent la durée aux dimensions ; un son n'a que sa durée.
- `Ctrl+C` copie le fichier seul, sans bitmap : collé dans Discord, c'est la
  vidéo qui part, pas une image fixe.

### Aperçu d'un média

La lecture démarre à l'ouverture. Une barre en bas porte lecture/pause, la
progression (clic ou glisser pour se déplacer), le temps et le volume.

| Entrée | Action |
|---|---|
| `Espace` | lecture / pause ; relance depuis le début une fois la fin atteinte |
| `Échap` | ferme |
| flèches gauche / droite | fichier précédent / suivant |
| `Maj` + flèches gauche / droite | recule / avance de 5 s |
| `M` | coupe ou rétablit le son |
| molette, glisser, `0` | zoom, déplacement et ajustement d'une vidéo (§9) |

- `Espace` ne ferme donc pas l'aperçu d'un média, contrairement à celui d'une
  image ou d'un modèle.
- Le volume et la coupure du son sont mémorisés dans la config.
- Changer d'onglet met la lecture en pause.
- Un fichier réécrit pendant la lecture est rechargé.

## 18. macOS

Les décisions du portage et leurs motifs sont dans
[le document de conception](superpowers/specs/2026-12-24-macos-port-design.md).
Ce qui change pour qui utilise l'app :

| Sujet | Sur Mac | Conception |
|---|---|---|
| Cible | macOS 14 ou plus, Apple Silicon, Rust 1.92 ou plus | « Hors périmètre » |
| Ouverture | `moz`, « Ouvrir avec », service du Finder sur un dossier, icône du Dock | « Ouverture de l'app » |
| Fenêtres et copie | équivalents AppKit ; `Cmd+C`, `Cmd+Option+C`, glisser en copie seule | « Fenêtres et souris », « Presse-papier et glisser vers l'extérieur » |
| Raccourcis et libellés | `Cmd` pour `Ctrl`, avec des exceptions | « Raccourcis et libellés » |
| HEIC, HEIF, AVIF | décodés par macOS, rien à installer | « Formats, polices et cache » |
| Vidéo et audio | décodés par macOS, FFmpeg en repli s'il est installé | « Repli sur FFmpeg » |
| Modèles 3D | glisser fait tourner, `Maj` + glisser déplace | « Modèles 3D au trackpad » |
| Scratchpads | ceux de ce Mac, sans choix de source | « Scratchpads » |
| Surveillance | chemins ramenés à celui ouvert dans l'onglet | « Surveillance des dossiers » |
| Distribution | app construite sur son Mac, sans notarisation ni téléchargement public | « Construction et installation » |

### Vidéo et audio sur Mac

macOS décode les vidéos et les sons, sans FFmpeg embarqué. La grille et l'aperçu
suivent le §17.

**Repli sur FFmpeg.** Il faut celui de l'utilisateur (`brew install ffmpeg`),
cherché dans `/opt/homebrew/bin`, `/usr/local/bin`, puis le `PATH`. Il est
facultatif et sert dans trois cas :

- MKV et WebM, que macOS ne lit pas ;
- un autre fichier que macOS refuse (un OGG sous macOS 14, par exemple) ;
- une vidéo dont macOS ne décode pas l'image (VP9 dans un MP4).

Après son installation, `Cmd+R` suffit, sans redémarrer l'app. Il relance
aussi l'aperçu resté sur le message d'installation ; une fenêtre séparée ne
tient pas compte de `Cmd+R`, il faut la fermer et la rouvrir.

**Vignettes et conversion.** Pour la grille, FFmpeg extrait une image ou le son,
sans convertir. La conversion démarre à l'ouverture de l'aperçu, qui affiche
« Conversion… 42 % » par-dessus la vignette. Les pistes H.264, H.265, AAC et MP3
sont copiées sans réencodage ; les autres deviennent H.264 et AAC. Seules la
première piste vidéo et la première piste audio sont gardées. Fermer l'aperçu ou
passer à un autre fichier arrête la conversion.

**Fichier en cours d'écriture.** Un fichier à convertir qui vient de changer n'est
converti qu'après 3 secondes sans modification. L'aperçu affiche alors
« En attente de la fin de l'écriture… ». Si le fichier change encore après une
conversion, le délai double à chaque fois, jusqu'à 60 secondes.

**Cache.** Les fichiers convertis vont dans `~/Library/Caches/image-moz/media`,
jamais à côté de l'original. Un fichier inchangé n'est pas reconverti tant que sa
conversion reste dans le cache. Au-delà de 2 Go, les moins récemment lus sont
supprimés ; celui qui vient d'être converti reste, quelle que soit sa taille.
`Ctrl+C` (`Cmd+C`) et le glisser donnent toujours l'original.

**Messages.**

| Message | Quand |
|---|---|
| « Format non lu par macOS. Installez FFmpeg : `brew install ffmpeg` » | MKV, WebM ou OGG refusé, sans FFmpeg |
| « Vidéo illisible : Fichier multimédia illisible ou incomplet » (« Son illisible » pour un son) | autre fichier refusé par macOS sans FFmpeg, ou illisible aussi pour FFmpeg |
| « Vidéo illisible : Aucune image lisible dans cette vidéo » | vidéo que macOS ouvre sans pouvoir décoder son image (VP9 dans un MP4), sans FFmpeg |
| « Vidéo illisible : Conversion impossible par FFmpeg » (« Son illisible » pour un son) | la conversion échoue ou n'avance plus pendant 2 minutes |
| « Vidéo illisible : Le chargement du fichier prend trop de temps » (« Son illisible » pour un son) | macOS ou `ffprobe` ne répond pas en 20 secondes |

Limites connues :

- Si l'app plante, une conversion peut continuer à tourner.
- Certaines vidéos HDR en WebM peuvent paraître ternes une fois converties.
- Sans FFmpeg, un VP9 dans un MP4 est signalé illisible dans la grille. Son
  aperçu affiche « Vidéo illisible : Aucune image lisible dans cette vidéo »,
  sans jouer le son, et rien ne propose d'installer FFmpeg.
- L'app n'a jamais été essayée sur deux écrans d'échelles différentes.

## Annexe — briques envisagées (à valider à l'implémentation)

Indicatif, non décidé : `eframe`/`egui`, `image` (features formats + `exr`),
`notify` + `notify-debouncer-full`, `rfd` (sélecteur de dossier), `arboard`
(bitmap) et `clipboard-win` ou `windows` (format fichier `CF_HDROP`, pour poser
les deux formats sur le même presse-papier), `serde` + `serde_json` pour la
config, `directories` pour les chemins Windows.
