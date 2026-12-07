# Glisser vers l'extérieur et visualiseur détaché

## Intention

Sortir une image de l'app sans passer par l'Explorateur (email, éditeur) et
regarder des images dans des fenêtres à part, à côté de la grille.

## Glisser vers l'extérieur

Décidé :
- Glisser une tuile donne le fichier. Si la tuile fait partie de la sélection,
  toute la sélection part.
- Toujours le fichier original, y compris EXR, HDR et modèles 3D.
- Toujours une copie, jamais un déplacement.
- Dans l'aperçu et le visualiseur, on glisse depuis le nom en bannière. Glisser
  sur l'image continue de la déplacer.

Proposé :
- Glisser une tuile non sélectionnée la sélectionne et n'emporte qu'elle.
- Relâcher sur une fenêtre d'Image Moz ne fait rien.

## Visualiseur détaché

Décidé :
- `Ctrl+Espace` ouvre l'image focus dans une nouvelle fenêtre, à chaque fois.
  `Espace` garde l'aperçu dans la fenêtre.
- La fenêtre est indépendante de la grille.
- Elle s'ouvre avec la position, la taille et l'écran de la dernière fois.
- Flèches, zoom, `Ctrl+C` y fonctionnent ; `Échap` la ferme.

Proposé :
- Mêmes commandes que l'aperçu : `Ctrl+Alt+C`, `0`, orbite 3D, `U`, et `Espace`
  ferme aussi.
- Les flèches parcourent la liste de la grille telle qu'elle était à l'ouverture
  (tri et filtres compris). Les fichiers arrivés ensuite n'y sont pas, les
  fichiers supprimés sont sautés.
- Si le fichier affiché est réécrit, la fenêtre le recharge. S'il est supprimé,
  elle l'indique et reste ouverte.
- Fermer l'onglet ou la fenêtre d'origine ne ferme pas le visualiseur. L'app se
  termine quand la dernière fenêtre, visualiseurs compris, est fermée.
- Si la position mémorisée est déjà occupée par un visualiseur, le suivant est
  décalé en cascade.
- Les visualiseurs ne sont pas restaurés au lancement.
- `Ctrl+Espace` depuis l'aperçu ouvre la fenêtre et referme l'aperçu.
- Titre de fenêtre : le nom du fichier.

## Hors périmètre

Déposer des fichiers dans un dossier affiché, déplacer ou supprimer, faire
suivre la sélection par un visualiseur.

## Approches

- **Glisser** : API OLE de Windows (`DoDragDrop`, `CF_HDROP`) avec la crate
  `windows` déjà présente. Retenue : elle réutilise la liste de fichiers du
  presse-papiers (`platform.rs`). La crate `drag` ajouterait une dépendance pour
  le même résultat.
- **Fenêtre** : viewport egui secondaire dans le même processus, comme les
  onglets détachés. Retenue : elle réutilise `PreviewState` et `preview_view`.
  Un second processus casserait l'instance unique.

## Vérification

Scénarios dans `tests/e2e` pour `Ctrl+Espace`. Le glisser vers une autre
application se vérifie à la main (Explorateur, client mail, éditeur d'images).

`docs/spec.md` (§8, §9, §11) est mis à jour avec le code.
