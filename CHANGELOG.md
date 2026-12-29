# Changelog

Todas las versiones notables de NextSync se documentan aquí. El formato sigue [Keep a Changelog](https://keepachangelog.com/es/1.1.0/) y el versionado es **+0.0.2 por release, reiniciado en 0.1.4** (decisión del usuario, 22-Ago-2026; sustituye al +0.02 anterior).

## [0.44.24] - 2026-12-29

### Added

- OpenCloud accounts receive remote changes in real time over the server's SSE stream instead of waiting for the next poll. The connection reconnects after suspend and recovers changes made while it was reconnecting (#346, #376).
- Remote listing runs in parallel and shows the number of files discovered while a run is prepared (#367).

### Fixed

- Sync safety in the native engine: a file that failed to download is never deleted on the server (#355), unsynced local files survive when the server deletes their folder (#411), a remote rename that collides with a local file keeps the local copy (#417), deleting one side keeps the newer side (#412), edits made while a run is in flight are kept (#413, #374), nothing is uploaded into a folder the server could not list (#364), another remote folder's journal is never reused (#371), failed files are tried again and the skipped ones reported (#416), a complete or outdated `.part` file starts over (#360), transfers limit silence instead of total time (#419), and an item-level 403 is a per-item failure instead of rejecting the whole run (#415).
- OpenCloud TUS uploads send the decoded path and checksum metadata, fixing names with spaces or accents and 412 responses (#420).
- Uploads are guarded with the listed ETag (#414). The deletion guard keeps mid-run deletions in its baseline and does not fire on a rescan (#375, #370). The deletion approval reaches the engine and is shown on screen (#418).
- A removed folder releases its sync permit (#372), folders added while the app is running are wired in (#356), sync no longer stays held on an allowed Wi-Fi network (also inside the Flatpak sandbox, #377, #435), the last failure is kept and transient failures are retried with their cause logged (#373), and the watcher backs off when the watch limit is reached and honors its lifecycle (#378).
- The conflict buttons no longer do the opposite (#369), and file choosers open on top of their window one at a time (#365).
- Dependency advisories in rustls, rusqlite and serde_json (#379).
- The Flatpak bundle is restored in releases. The workflow checks the manifest checksum and installs the Rust extension matching the GNOME SDK (#347).

## [0.44.22] - 2026-11-28

### Changed

- Remote discovery prunes unchanged subtrees. The engine reuses each directory's ETag from its parent listing and skips the whole subtree when it matches the journal, so one remote change no longer re-walks every directory of the folder (a first pass after a restart used to spend minutes per folder on a sequential PROPFIND walk). Ancestor ETags are refreshed after remote mutations, and missing or stale ETags still fall back to a full PROPFIND for that directory (#344).

## [0.44.20] - 2026-11-12

### Added

- Per-account conflict policy in Advanced synchronization. Keeping both copies stays the default; "keep the newest" discards the older side and never writes a conflicted copy to the folder. A file/directory collision always keeps both, because dropping a directory is destructive (#338).

## [0.44.18] - 2026-11-12

### Fixed

- The local watcher always ignores the app's own state directory. It used to depend on a configured pattern and the defaults do not include one for it, so every journal write re-armed the scheduler and opening an account started a full cycle each time (#337, #324).

## [0.44.16] - 2026-11-09

### Fixed

- The deletion guard no longer mistakes a mass rename for a mass deletion. It stores each file's size and mtime and cross-matches disappeared files against newly created ones, so a bulk rename (for example a photo renamer rewriting names from EXIF) no longer fires a false deletion alert or churns the server trash bin (#335).

## [0.44.14] - 2026-11-09

### Changed

- The OpenCloud space selector labels received shares (`2026 (shared)`) and sits right above the remote folder field it narrows (#333).
- A space without subfolders says so in the caption instead of leaving the drop-down on GTK's "(None)".

## [0.44.12] - 2026-11-09

### Changed

- The Local folder field of Add Folder defaults to the documents folder (`~/Documentos`, or `~/Documents` when that is the localized name) for OpenCloud accounts. Nextcloud keeps `~/NextCloud` (#331).
- The folder chooser title follows the account provider instead of saying NextCloud for every account.

## [0.44.10] - 2026-11-09

### Fixed

- The remote folder picker no longer offers the space id as a folder. OpenCloud echoes the href of the requested space unescaped while the request percent-encodes the id, so the root was taken for a child and appeared as one long entry (#329).
- Applies to any Nextcloud login that the URL escapes as well (`@` -> `%40`).

## [0.44.8] - 2026-11-08

### Fixed

- OpenCloud received shares are offered by their original name and synchronize against their own space. The Add Folder list used to read the Nextcloud tree, which on OpenCloud exposes the aggregate `Shares` jail, so a shared folder showed up as "shares" and could not be synchronized (#327).

### Changed

- The Add Folder dialog and the setup wizard choose the OpenCloud space per folder (personal space, project spaces and received shares), and the remote folder picker reads the chosen space.

## [0.44.6] - 2026-11-07

### Fixed

- The local watcher matches every path component against the exclude patterns, so its own `.nextsync/state.db` writes no longer re-trigger a sync every few seconds (#324).

## [0.44.4] - 2026-11-07

### Changed

- Account cards compact the connection status, storage used and synchronized file count into one line (#322).

## [0.44.2] - 2026-11-07

### Added

- OpenCloud account cards show the storage used through LibreGraph, adding the visible drives, instead of leaving the line empty (#320).
- Account cards show the number of synchronized files in small print, summed from the local journals of every folder.

### Changed

- Add Folder moves to the application menu and the wizard names the target account (#318).

## [0.44.0] - 2026-11-07

### Added

- Add Folder lives above the folder list in the main window and opens the wizard for the active account, without going through Preferences (#316).

### Changed

- The Add Folder row leaves Preferences, so the action has a single obvious home.

## [0.43.28] - 2026-11-07

### Added

- Preferences opens an Account page with a selector: hidden files, Add Folder, proxy and TLS certificates, authentication and account removal all apply to the account chosen in the dropdown (#314).

### Changed

- The account settings panel leaves the main window, which keeps only folders, status and Sync Now.
- Switching accounts in the selector is instant, without the sliding transition.

## [0.43.26] - 2026-11-07

### Added

- Per account hidden files toggle in Settings, so folders like `.private` can be synchronized from the interface instead of editing the configuration file (#306).
- Add Folder lives in Settings > Synchronization, replacing the detached button in the account summary (#311).

### Fixed

- Folders of the same account take turns fairly: the permit waiter keeps its FIFO position until its callback claims the turn, so continuous changes in one folder no longer starve the rest (#309).
- Opening Preferences no longer aborts the application: the push state subscription resolves the runtime before building the view instead of borrowing the window again inside the callback (#307).
- The Flatpak manifest tracks the current release and uses the current `app-id` key (#305).

## [0.43.24] - 2026-11-06

### Added

- The deletion review counts the local conflicted copies left for each missing file and can restore the newest one under its original name, which is often the only thing a file deleted on both sides still has going for it (#302).

### Fixed

- The Spanish catalog source no longer drifts from the shipped translations: eleven strings the interface already translated were missing from `po/es.po`, two unused entries and the old legal paragraph that mentioned nextcloudcmd were still there.

## [0.43.22] - 2026-11-06

### Added

- Every row of the deletion review says whether the file still exists on the server, and group rows count how many are already gone, so the answers are chosen knowing which ones can still be recovered (#294).

## [0.43.20] - 2026-11-06

### Added

- Large files download in parallel byte ranges when the server honours them, with the finished ranges remembered so a restart resumes where it stopped (#272).

### Fixed

- The engine no longer treats its own `.part`, `.part.ranges` and `.part.etag` files as user files and uploads them (#272).

## [0.43.18] - 2026-11-06

### Fixed

- A remote entry the local scan hides or excludes is no longer planned as a deletion. With hidden files disabled, every hidden entry on the server used to look locally deleted and had its removal propagated (#271).

## [0.43.16] - 2026-11-06

### Fixed

- Turning server push on or off now applies immediately instead of waiting for a restart, and the four remaining push state messages are translated (#287).

## [0.43.14] - 2026-11-06

### Changed

- The push status row is driven by a subscription from the account runtime instead of timers, so it is never stale while the page is open.

## [0.43.12] - 2026-11-06

### Changed

- The push status row no longer polls every two seconds: it reads when it appears, when the page is mapped, and once three seconds later.

## [0.43.10] - 2026-11-06

### Added

- The Remote Changes group shows the state of the push channel, so a server without notify_push no longer leaves the user guessing why push is silent (#283).

## [0.43.8] - 2026-11-06

### Fixed

- The About window no longer claims that files and conflicts are delegated to `nextcloudcmd`, and it states the versions actually tested (#282).
- Push state messages go through the translation layer, so a Spanish UI no longer shows them in English (#282).

## [0.43.6] - 2026-11-06

### Fixed

- `native-engine-cli` accepts `--db-path` again. Without it, diagnostic dry runs wrote into the live app journal and the delete guard aborted real syncs (#279).
- The two Secret Service tests no longer share a keyring item, which made the suite fail intermittently under parallel threads (#280).

## [0.43.4] - 2026-11-06

### Fixed

- Never rename a directory when resolving a conflict: a directory conflict moved the whole local tree to `(Nextcloud conflicted copy ...)`, which then cascaded into remote deletions and a full re-download (#278).

## [0.43.2] - 2026-11-06

### Fixed

- Tray icon: retry the status notifier registration when the watcher is not
  up yet, so the icon no longer disappears at startup.

## [0.43.0] - 2026-11-06

### Removed
- The external sync engine backend. nextsync no longer runs nextcloudcmd or opencloudcmd, and the setup wizard no longer requires them.

### Added
- Retry blacklist for transfers that keep failing, ported from the official clients.
- Twenty two regression tests derived from the Nextcloud and OpenCloud desktop sources.

### Fixed
- Mass deletion guard no longer aborts small legitimate deletions.
- Remote paths are validated before touching the local filesystem.
- The account password is redacted from debug output.
- Chunked uploads send their SHA1 checksum on the final MOVE.
- Uploads of a resumed file can no longer publish mixed chunks.

## [0.42.2] - 2026-11-05

### Changed

- Downloads and uploads now run in parallel with a bounded worker pool
  (`NATIVE_DOWNLOAD_WORKERS` and `NATIVE_UPLOAD_WORKERS`, default 4).
- Remote metadata is refreshed with one `Depth: 1` listing per touched
  directory instead of one `PROPFIND Depth: 0` per transferred file.

## [0.42.0] - 2026-11-05

### Fixed

- The native engine loaded no TLS root certificates, so every HTTPS request
  to a CA-signed server panicked (#265). It now builds its client from the
  system certificate store.

### Added

- Byte-level progress and resumable transfers in the native engine (#265).

## [0.41.0] - 2026-11-05

### Added

- Native Rust sync engine, opt-in per account in Settings, that replaces
  `nextcloudcmd` and `opencloudcmd`: WebDAV discovery, its own SQLite journal,
  per-file progress, conflict handling compatible with the existing conflict
  resolver, delete guard and cancellation.
- Chunked uploads on Nextcloud and TUS uploads on OpenCloud, with resume.
- Bandwidth-free, Qt-free synchronization: the Flatpak build no longer needs
  the command line clients.

## [0.2.32] - 2026-09-18

### Changed

- Credential operations reuse one process-wide Secret Service session instead of opening a fresh D-Bus + DH session per call, reconnecting exactly once on transport/stale-session failures (#221). Reduces exposure to the upstream gnome-keyring session-negotiation crash (#216, Ubuntu bug 2161749).

## [0.2.30] - 2026-09-17

### Added

- One-click sync engine installation from within the app: the blocking wizard dialog and the folder menu can install the provider's engine with administrator rights (pacman/apt/dnf/zypper) and retry the folder afterwards; other distributions get the exact command to copy (#218).

## [0.2.28] - 2026-09-17

### Fixed

- Recover from a locked password keyring without restarting the app: the app tries to unlock the collections itself (GNOME collections sharing the session password unlock without prompting) and retries the lookup once; after the fast retry budget, a slow periodic watch keeps checking until the keyring is unlocked by any means (#214).

## [0.2.26] - 2026-09-17

### Added

- The setup wizard blocks finishing when the selected provider's sync engine is not installed, with an actionable hint naming the package (nextcloud-client / opencloud-desktop). The check re-evaluates for the newly selected provider (#210).
- The Arch package lists both sync engines as optional dependencies and warns on install/upgrade when neither nextcloudcmd nor opencloudcmd is available.

## [0.2.24] - 2026-09-17

### Fixed

- Folders no longer stay Offline after connectivity returns when the recovery probe fired while the machine was offline: the probe is re-armed on network restore and synchronization resumes on its own, without a manual sync or an app restart (#207).

## [0.2.22] - 2026-09-17

### Fixed

- Detect a missing sync engine (nextcloudcmd / opencloudcmd) and report a distinct "sync engine is not installed" state instead of a false "Synchronization completed" from the unchanged-ETag interval shortcut while nothing was actually synchronized (#209).
- A configured engine path that no longer exists resolves as missing engine instead of a generic spawn failure.

## [0.2.20] - 2026-09-08

### Mejorado
- **El resumen de un borrado masivo ahora muestra una vista previa de los archivos sueltos**: cuando la revisión se agrupa por carpeta (más de 50 archivos), los archivos que estaban en el nivel raíz ya no se reducen a un simple contador. Ahora se agrupan en una fila expandible "En el nivel raíz · N archivos" con una vista previa de los primeros 15 y un "y M más…", para que veas qué se va a borrar sin tener que recorrer una lista de cientos de filas.

## [0.2.18] - 2026-09-08

### Añadido
- **La app avisa de un borrado masivo pendiente de revisión (#203)**: cuando el guard de borrado detecta que un número anómalo de archivos ha desaparecido de la carpeta local y pausa la sincronización para protegerlos, ahora aparece una notificación de escritorio de prioridad urgente. La notificación explica que la sincronización se pausó antes de que esos archivos se eliminaran del servidor y ofrece un botón **Revisar ahora** que abre directamente el diálogo de revisión, aunque la app esté solo en la bandeja del sistema. Solo los borrados locales disparan esta revisión; los originados en el servidor, la web o el móvil los gestiona el motor y no requieren confirmación local.

## [0.2.16] - 2026-08-27

### Corregido
- **El icono de la bandeja ya no se queda clavado en "sincronizando" (#197)**: al liberar el permiso global de sincronización se despertaba a una sola carpeta en espera; si esa carpeta no podía arrancar (p. ej. un aviso sobrante con la cola ya vacía), el turno se perdía y las demás carpetas quedaban en cola para siempre sin que nada corriera - el estado agregado leía "sincronizando" perpetuo aunque todo estuviera en reposo. Ahora el turno se pasa a la siguiente carpeta en espera. La carrera se volvió visible con la puerta ETag (#189), que hace las ejecuciones milisegundos largas.

## [0.2.14] - 2026-08-26

### Cambiado
- **El ETag de cada carpeta se guarda entre reinicios (#195)**: el ETag que el sondeo periódico usa para saber si algo cambió en el servidor (del #189) ahora se persiste en el directorio de estado de la app y se restaura al arrancar. Antes, al reiniciar la app, el primer sondeo de cada carpeta re-escaneaba el árbol completo aunque no hubiera cambios remotos; ahora ese primer sondeo salta la reconciliación si el servidor no ha cambiado, como el resto de sondeos.

## [0.2.12] - 2026-08-26

### Corregido
- **Una carpeta ya no se re-ejecuta por sus propios eventos de archivo (#181)**: el motor `nextcloudcmd` escribe su registro de sincronización dentro de la carpeta sincronizada, y ese árbol lo vigila el watcher de inotify; cada ejecución generaba eventos locales que re-encolaban la carpeta (8 ejecuciones del motor en 27 segundos, "la carpeta salta"). Ahora, durante la ejecución y el enfriamiento, el feedback local autogenerado se descarta: una carpeta solo vuelve a sincronizar por un cambio real, no por su propio trabajo.
- **El asistente de configuración ya carga las carpetas remotas (#147)**: tras iniciar sesión (navegador o manual), el campo de contraseña se vacía y el secreto vive en el llavero; el selector de carpetas del asistente leía el campo vacío y se abría sin lista. Ahora resuelve la credencial del llavero.
- **Crashes GTK intermitentes durante la sincronización (#153)**: las listas de Conflictos, Recientes y Borrados se vaciaban con `unparent()`, dejando filas fantasma en el `GtkListBox` que terminaban en SIGSEGV (el crash que llevabas semanas viendo). Ahora se vacían con `remove_all()`.
- **El test flaky del login_flow ya no falla (#174)**: el servidor de prueba responde cada petición por URL en vez de una secuencia posicional; verificado 60/60 ejecuciones sin el `PollHttp 400` (antes ~1/143).

### Cambiado
- **La revisión de borrado masivo se agrupa por carpeta de nivel superior (#182)**: en vez de una lista plana de hasta 100 rutas, una limpieza grande (SDK vendored, virtualenvs, cachés) se muestra agrupada por directorio con contador y filas expandibles, para que se vea de un vistazo qué se va a borrar.

## [0.2.10] - 2026-08-26

### Cambiado
- **El sondeo periódico remoto ya no re-rastrea la carpeta si no ha cambiado nada (#189)**: antes, cada intervalo remoto (por defecto cada 10 minutos) lanzaba una reconciliación completa de la carpeta, re-descubriendo todo el árbol y generando decenas de miles de eventos aunque no hubiera ningún cambio en el servidor (visible como "sigue sincronizando sin tocar archivos"). Ahora, antes de reconciliar en un disparo puramente periódico, la app consulta el ETag de la raíz de la carpeta con una petición ligera (un solo PROPFIND); si el ETag no ha cambiado, salta la reconciliación completa y la carpeta se queda al día. Solo los disparos manuales, de inotify, de arranque, de push, de reanudación y de recuperación fuerzan siempre la reconciliación.
- **En el mismo sondeo, si el ETag no se puede leer**: se reconcilia (no se salta) para no perderse un cambio real.

## [0.2.8] - 2026-08-26

### Añadido
- **Cada cambio remoto sincroniza solo la carpeta que lo contiene (#183)**: ahora se resuelve el identificador de archivo que manda el servidor (`notify_file_id`) contra el registro de sincronización de cada carpeta, y solo la carpeta que realmente contiene el archivo se vuelve a sincronizar. Antes, un cambio en una carpeta re-rastreaba las carpetas de la cuenta. Si el servidor aún no manda el identificador, se mantiene el comportamiento anterior (sincronizar todas) por seguridad.
- **Una carpeta que falla repetidamente se retrasa en vez de machacar el servidor (#184)**: tras 3-4 fallos seguidos espera 10 segundos, 5-6 fallos espera 30 y a partir de 7 espera 60, antes de volver a intentarlo (igual que el cliente oficial). Se limpia en cuanto la carpeta sincroniza bien.
- **El intervalo de sondeo remoto se salta cuando el push está activo (#185)**: mientras el canal de notificaciones push de la cuenta está conectado (que ya avisa de cambios en tiempo real), el sondeo periódico de intervalo remoto se omite para no hacer una reconciliación completa encima.
- **El push detecta conexiones muertas y no reintenta credenciales sin límite (#186)**: el canal de notificaciones rastrea la actividad; si el servidor deja de responder durante 75 segundos, se reconecta (evita quedarse mudo en una conexión a medias). Además, si la autenticación del push falla 3 veces seguidas, deja de reintentar en bucle y espera a que se restaure la red o la configuración.

## [0.2.6] - 2026-08-26

### Añadido
- **La cuenta pasa a estar sin conexión cuando su servidor no responde (#179)**: si una sincronización falla y una comprobación rápida de salud contra el servidor no responde (o devuelve un 5xx), la cuenta ya no muestra "Conectado" ni sigue reintentando en cada disparo: queda marcada como sin conexión y la carpeta muestra "Sincronización bloqueada: el servidor no está disponible". Una comprobación de recuperación cada 30 segundos detecta cuándo el servidor vuelve y reanuda la sincronización sola, sin esperar al siguiente intervalo.
- **Las demás cuentas siguen sincronizando**: una cuenta sin conexión deja de ocupar el permiso global de sincronización, así que las carpetas de otras cuentas no se quedan "Esperando..." detrás de un servidor caído.

## [0.2.4] - 2026-08-23

### Cambiado
- **Las contraseñas de las cuentas se cachean en memoria (#178)**: antes, cada consulta de credenciales abría una conexión nueva al servicio de secretos con su negociación cifrada completa (hasta 3 por consulta, por cada carpeta, cada pocos minutos). Ahora cada contraseña se lee del llavero una vez por proceso y se sirve desde memoria, siguiendo el patrón de los clientes de escritorio de referencia. La escritura (`set`) actualiza la caché al momento, el borrado la limpia, y si una sincronización demuestra que la contraseña ya no vale (autenticación rechazada), la caché se invalida sola para que la siguiente consulta relea el llavero después de "Iniciar sesión de nuevo". Efecto colateral deseado: mucha menos exposición a bloqueos transitorios del llavero a mitad de sesión.

## [0.2.2] - 2026-08-23

### Corregido
- **Mensaje de espera coherente (#169)**: cuando varias carpetas estaban en cola tras el permiso global de sincronización, todas repetían "Esperando a que termine <carpeta>…" (y podían nombrar una carpeta que ya estaba sincronizada). Ahora solo la carpeta que está la primera en la cola nombra a la que espera; el resto muestran el genérico "Esperando a que termine otra carpeta…".
- **El almacén de contraseñas ya no se queda bloqueado hasta reiniciar (#170)**: tras iniciar sesión, el servicio de secretos a veces no está listo y la primera sincronización daba "almacén de contraseñas bloqueado"; ese estado solo se limpiaba con el siguiente disparo externo, que podía no llegar, y la cuenta quedaba clavada hasta reiniciar la app. Ahora un bloqueo transitorio programa un reintento con espera creciente y acotado, y se limpia solo cuando el servicio vuelve a estar disponible. Si la colección está genuinamente bloqueada, se detiene tras unos intentos en vez de reintentar sin fin.

## [0.1.8] - 2026-08-23

### Corregido
- **Las filas explican por qué esperan (#165)**: cuando una carpeta está en cola detrás del permiso global de sincronización, la fila ya no muestra solo "A la espera", sino el motivo con el nombre de la carpeta que está sincronizando ("Esperando a que termine <carpeta>…"). Antes era genérico y no se sabía a qué se esperaba.
- **Un conflicto ya no entra en bucle (#165)**: si una sincronización termina con copias en conflicto, la app dejaba de re-encolar el feedback local y la carpeta entraba en un ciclo de re-sincronización (una carpeta grande con conflictos sin resolver rebotaba sin parar mientras las demás esperaban). Ahora se queda en "revisa el registro" hasta que lo resuelvas, y solo los disparos de intervalo/remoto reintentan.
- **El resumen de cuenta es coherente con el icono (#165)**: antes podía decir "Conectado" junto a una luz roja, porque el texto solo distinguía "Sin conexión" mientras el icono marcaba la severidad. Ahora el texto acompaña a la luz: error de sincronización, credenciales rechazadas, almacén de contraseñas bloqueado, revisar borrados masivos o sin conexión.

### Cambiado
- **Terminología ES del guard de borrado**: "eliminaciones" pasa a "borrados masivos" en las cadenas del guard (review, aprobar, ninguna pendiente).

## [0.1.6] - 2026-08-23

### Corregido
- **Cuenta sin conexión cuando el servidor no responde (#162)**: antes el estado "sin conexión" solo venía del monitor de red de la máquina, así que con la red en orden pero el servidor caído (un host que se apaga o un IP dinámica que deja de resolver) la cuenta seguía mostrando "Conectado" y las carpetas se quedaban en un bucle de "sincronizando/a la espera" mientras el motor colgaba contra el servidor inaccesible. Ahora un fallo de transporte en el paso de preparación del directorio remoto marca esa carpeta como "Sin conexión", la cuenta deja de decir "Conectado" y no se lanza el motor contra un servidor inaccesible.
- **El cambio es por cuenta y por carpeta**: una cuenta con el servidor inalcanzable pasa a "Sin conexión", mientras las cuentas con servidor accesible siguen sincronizando sin afectarse.
- **Recuperación automática**: en el siguiente disparo automático, si el servidor ya responde, la carpeta vuelve a sincronizar sola.

## [0.1.4] - 2026-08-22

### Nota de versionado
- La numeración abandona el esquema 0.12x y se reinicia en **0.1.4**; desde aquí, +0.0.2 por release.

### Añadido
- **"Acerca de" en el menú de la bandeja (#155)**: última posición del menú, mismo diálogo que el menú de la ventana.
- **Estructura de proyecto canónica (#156)**: metainfo AppStream (validado con appstreamcli e instalado por el paquete), SECURITY.md, código de conducta (Contributor Covenant 3.0), CONTRIBUTING.md con la lista del bump de versión, plantillas de issue (bug y feature) y badge/enlaces de la web pública en los README.

### Corregido
- **Arranque secuencial en orden estable (#154)**: el backlog de arranque se pedía iterando un mapa hash con orden aleatorio por proceso, así que cada lanzamiento atacaba las carpetas en orden distinto. Ahora se sincroniza una carpeta cada vez, en el orden configurado, con tests de regresión.
- **Iconos del menú de la bandeja legibles en oscuro (#157)**: los iconos llevaban un gris oscuro fijo que desaparecía en temas oscuros; ahora usan un gris neutro visible en ambos temas, "Registro" tiene su propio glifo (antes duplicaba el de "Abrir") y "Acerca de" usa una variante de color fijo en vez del simbólico que el host de la bandeja pintaba negro.

## [0.122.0] - 2026-08-22

### Corregido
- **Las filas de carpeta vuelven a actualizarse en vivo (#151)**: regresión de la v0.118.0 - la vista soltaba cada fila nada más construirla y el Drop del #121 desuscribía sus callbacks, congelando cada fila en su estado inicial (sin spinner, sin barra, sin progreso por archivo) hasta cambiar de cuenta y volver. La vista ahora retiene sus filas mientras están en pantalla, con test de regresión.
- **Progreso por archivo también en el primer sync tras arrancar (#148)**: al conectar el forwarder durante un sync ya en marcha, el flag de run activo se siembra desde el scheduler; antes se descartaban todos los eventos del primer sync.
- **La fila se redibuja tras cada actualización (#150)**: `queue_draw` forzado sobre el slot y el label de progreso; antes un sync completado podía quedar mostrando "Sincronizando…" hasta interactuar.
- **Estado en cola más claro (#151)**: "Sincronización programada" pasa a "A la espera" ("Waiting to synchronize") en la fila, la bandeja y el mensaje del scheduler.

## [0.120.0] - 2026-08-21

### Corregido
- **El push se reconecta al cambiar la contraseña (#133)**: tras una re-autenticación, el canal push usa la contraseña nueva de inmediato; antes seguía con la antigua hasta una reconexión casual.
- **El overflow del watcher ya no se pierde (#134)**: la señal de rescan se guarda en un flag atómico que no compite con el buffer lleno; antes podía descartarse y se sincronizaba desde un stream parcial.
- **El avatar se borra al quitar la cuenta y se limita su tamaño (#135)**: la caché de avatares ya no deja huérfanos ni persiste cuerpos desmedidos.
- **Escritura de configuración durable (#136)**: nombres temporales únicos (pid+contador) y fsync del directorio tras el rename; antes dos instancias podían pisarse y un corte de luz deshacía el cambio.
- **schema_version ilegible se rechaza (#137)**: un valor no entero/negativo ya no se trata como v1 y no migra datos corruptos.
- **color_scheme validado (#138)**: solo `system`/`light`/`dark` llegan al conmutador de tema; cualquier otro valor cae al predeterminado.
- **Secreto no UTF-8 ya no se corrompe en silencio (#139)**: la tienda de credenciales devuelve un error en vez de sustituir bytes inválidos.
- **El Debug redacta el secreto (#140)**: `DriverContext` y `CommandSpec` ya no imprimen la contraseña o el token en los logs.
- **Las notificaciones del servidor siembran la línea base una vez (#141)**: un primer sondeo vacío ya no hace que la primera notificación real se trague.
- **Catálogo ES sincronizado con el po y verificado en CI (#142)**: las 18 cadenas huérfanas vuelven al po, es.rs se regenera de él y el CI falla ante cualquier desviación.
- **Título del tray sin em dash (#143)**: "NextSync - {estado}" con guión normal.
- **Código muerto eliminado (#144)**: el parser `parse_metered` que solo usaba su propio test.
- **El progreso ya no reaparece tras terminar el run (#145)**: un flag compartido impide que los eventos residuales del buffer repinten el label después de que la sincronización acabó.

## [0.118.0] - 2026-08-21

### Corregido
- **Conservar remoto borra la copia conflictiva (#120)**: al resolver un conflicto con "Conservar remoto", la copia `(Nextcloud conflicted copy …)` se eliminaba; antes quedaba en disco y el mismo conflicto reaparecía en cada sincronización.
- **Suscripciones de fila desuscritas al descartar la fila (#121)**: cada fila de carpeta libera sus callbacks de estado y progreso al salir del árbol; antes quedaban vivos capturando widgets, el mismo vector de crash que #102 más una fuga de listeners.
- **La ventana de conflictos cacheada se resetea al cerrar (#122)**: "Resolver conflictos" de otra carpeta ya no reabre la ventana de la carpeta anterior con su poll detenido.
- **Rutas WebDAV con escape de porcentaje (#123)**: carpetas con espacios o acentos ("Música Albums") generan URIs válidas en MKCOL/PROPFIND; el nombre de usuario también se escapa.
- **Traducción de mensajes dinámicos (#124)**: "Eliminar {name}?", "No se pudo guardar la contraseña…" y "Espacio: {id}" se traducen de verdad vía catálogo, no claves dinámicas que jamás matcheaban.
- **Icono de éxito en pestaña Recientes en español (#125)**: las líneas localizadas ("Sincronización completada") reciben el check, no el icono de información.
- **El secreto de la cuenta se limpia del registro del motor (#126)**: si el motor imprime la contraseña o token, se redacta en el buffer de salida y en el log.
- **Un trigger que llega durante el enfriamiento arranca al terminar (#127)**: "sincronizar ahora" durante los 4 s de enfriamiento ya no se queda varado hasta el siguiente trigger.
- **El selector de carpetas remotas filtra por el nombre, no el path completo (#128)**: un login que contenga "trash"/"versions" ya no oculta todas las carpetas.
- **El texto "Conectado" sigue al estado (#129)**: al caer la conexión el resumen cambia a "No conectado", no solo el icono.
- **Toast de confirmación de borrado traducido (#130)**: "Escribe «remove» para confirmar la eliminación de la cuenta." en español.

## [0.116.0] - 2026-08-21

### Corregido
- **Autostart funcionando (#119)**: el binario acepta `--background` y arranca minimizado al tray, así la entrada de inicio de sesión ya no fallaba (antes la opción era rechazada y la app salía).

## [0.114.0] - 2026-08-21

### Añadido
- **Pestaña Eliminaciones en la ventana de actividad (#118)**: tercera pestaña con la lista de archivos detectados por el guard y acciones Aprobar/Restaurar, y estado vacío con `broom-sparkles` ("No hay archivos borrados que resolver").
- **Iconos en las pestañas**: Recientes (`message-circle-check`), Conflictos (`copy-x`) y Eliminaciones (`broom-sparkles`).

### Corregido
- **Iconos de actividad y conflictos a color fijo (#118)**: dejan de ser simbólicos oscuros y se ven.
- **Fondo unificado (#118)**: las listas van en un `Clamp`, sin el corte blanco/gris al ampliar.
- **Quitado el botón Cerrar redundante y el texto repetido** de la parte superior.

## [0.112.0] - 2026-08-21

### Corregido
- **Aprobar eliminaciones una vez ya desbloquea (#117)**: "Aprobar estas eliminaciones una vez" ahora salta el guard de borrado durante una sola sincronización, de modo que la carpeta se desbloquea y los borrados se propagan. Antes el bypass se reseteaba antes de la comprobación del guard y la carpeta quedaba bloqueada igual.

## [0.110.0] - 2026-08-21

### Corregido
- **Entrada "Revisar eliminaciones" duplicada (#116)**: el menú de carpeta ya no muestra la entrada dos veces; ahora es una entrada estática y el diálogo gestiona el caso sin alerta.

## [0.108.0] - 2026-08-21

### Añadido
- **Listado de eliminaciones en la revisión (#115)**: el diálogo de revisión muestra los archivos que el guard detectó como desaparecidos (con su número) en una lista desplazable, y quita el botón Cerrar redundante; Mantener en pausa es la opción por defecto.

## [0.106.0] - 2026-08-21

### Corregido
- **Luz de estado y conexión a color fijo (#114)**: la luz del sidebar (estado de la cuenta) y la fila de conexión de Ajustes de la cuenta pasan a iconos a color fijo (verde/azul/gris/rojo), dejando de verse en negro.

## [0.104.0] - 2026-08-21

### Corregido
- **Flecha de volver en Añadir cuenta (#111)**: el asistente embebido usa la flecha de volver de la ventana principal (que lo cierra) y ya no duplica los botones de minimizar/cerrar.
- **Icono de conexión más legible (#112)**: sube a 22 px como los iconos de fila.

### Añadido
- **Progreso a ancho completo con contador de archivos (#113)**: el texto de sincronización ocupa el ancho de la barra de progreso y muestra el número de archivos procesados ("subiendo x.txt · 7 archivos").

## [0.102.0] - 2026-08-20

### Añadido
- **Diálogo de revisión de eliminaciones (#105)**: una carpeta bloqueada por el guard de borrado ofrece "Revisar eliminaciones" en su menú, con Mantener en pausa, Restaurar desde Nextcloud, Aprobar estas eliminaciones una vez y el navegador de la papelera del servidor (solo Nextcloud).
- **"Resolver conflictos" en el menú de carpeta (#110)**: cada carpeta abre el resolvedor de conflictos acotado a esa carpeta, no solo la primera de la cuenta activa.
- **Añadir cuenta integrado en la ventana principal (#97)**: el asistente de configuración ya no es una ventana separada; se desliza sobre la vista de sincronización como Preferencias, con un botón Cancelar para volver.

### Corregido
- **Desactivar el guard de borrado desbloquea en caliente (#104)**: al desactivar "Protección contra borrado masivo" se limpia la alerta pendiente sin reiniciar la app.
- **"La cuenta necesita atención" dice el motivo (#95)**: se distingue entre credenciales rechazadas y sin credenciales guardadas, con el paso a seguir en el subtítulo de la fila.
- **Subtítulo "Sincronizado" duplicado (#108)**: en estado sincronizado solo se muestra "Sincronizado en local {carpeta}".
- **Icono de conexión más legible (#109)**: sube de tamaño para distinguirse como los iconos de fila.
- **Landing page integrada (#96)**: la web de NextSync pasa a estar en el repo, publicada en `nextsync.cloudless.club`.

## [0.98.0] - 2026-08-20

### Corregido
- **Iconos a color fijo en filas, conexión y menú (#103)**: los iconos de fila de carpeta, la fila de conexión de cuenta y el menú de bandeja pasan a SVGs a color fijo instalados en `scalable/apps`, igual que la bandeja. Las filas llevan su propio color por estado (verde ok, azul sincronizando, rojo error, gris pausa/sin conexión) y se elimina la recoloración por CSS que no se aplicaba en este sistema.

## [0.96.0] - 2026-08-20

### Corregido
- **Cierre de suscripciones al reconstruir la vista (#102)**: al cambiar de cuenta o refrescar, las suscripciones por carpeta de la vista anterior no se desuscribían y sus callbacks seguían tocando widgets ya descolgados del árbol, lo que producía un crash intermitente de layout en GTK. Ahora se desuscriben todas antes de descartar la vista.

## [0.94.0] - 2026-08-20

### Corregido
- **Color de los iconos Lucide (#101)**: la bandeja usa glifos Lucide con trazo blanco fijo; las filas de carpeta, la fila de conexión y el menú de bandeja usan el color de referencia simbólico de GTK para que el tema los recoloque. Se elimina el `currentColor` que provocaba trazados negros o iconos invisibles.

## [0.92.0] - 2026-08-20

### Corregido
- **Iconos Lucide oficiales en toda la app (#100)**: las filas de carpeta, la bandeja y el menú de bandeja usan iconos Lucide descargados tal cual, con el trazo correcto para cada tamaño. Las filas usan 2 px a 22 px; la bandeja usa 3 px. Se eliminan los SVGs custom de bandeja y las variantes de estado sin uso.

## [0.88.0] - 2026-08-20

### Corregido
- **Iconos Lucide a 22 px en filas de carpeta (#94)**: sube el tamaño de los glifos de estado de 16 px a 22 px para que no se lean como círculos vacíos.
- **"Sincronizado en local" solo en estado sincronizado**: el subtítulo con la ruta remota solo se muestra cuando la carpeta está en `Synchronized`; en cola, sincronizando o con error solo aparece el estado.
- **Llavero bloqueado vs credenciales ausentes (#98)**: cuando el Secret Service devuelve elementos bloqueados, el cliente los distingue de "no hay contraseña" y muestra "Password Keyring Locked" en vez de "Account Needs Attention", permitiendo que el reintento automático recupere la cuenta.

### Añadido
- **Barra de progreso del run bajo la fila (#90)**: una fina barra verde pulsa bajo una carpeta mientras se sincroniza.
- **Entrada "Pending changes…" bajo demanda (#92)**: la opción del menú de carpeta solo aparece cuando un scan encuentra cambios pendientes.

## [0.86.0] - 2026-08-20

### Corregido
- **Iconos Lucide por estado en las filas de carpeta (#94)**: cada estado lleva su propio glifo Lucide a 16 px con trazo 2 (no geometría improvisada ni trazo 3 de bandeja). Sincronizado = `circle-check` verde, sincronizando = `circle-ellipsis` verde y girando, pausado/cola = `circle-pause`, sin conexión = `globe-off`, y estados de atención (error, credenciales, llavero, revisión de borrados) = `info` en rojo. El spinner nativo de GTK retira de la fila.

## [0.84.0] - 2026-08-20

### Añadido
- **Avatares en la tarjeta de cuenta (#50)**: el fetch del avatar está cableado de verdad (antes solo existía en los tests); se confía en el body de imagen aunque el servidor responda 404 con el placeholder PNG. Caché local en `~/.local/state/nextsync/avatars/`.
- **Lista de carpetas remotas en el wizard (#82)**: al añadir una carpeta, un desplegable muestra las carpetas remotas existentes (Nextcloud) en vez de teclear la ruta; en OpenCloud se sigue introduciendo a mano.
- **Resolución de conflictos en bloque (#77)**: barra de acción para conservar Local o Remoto en todos los conflictos a la vez, con confirmación y contador.
- **Progreso por archivo en vivo (#86)**: la fila de carpeta muestra "subiendo x.txt · N" junto al spinner durante la sincronización.
- **Glifos de bandeja por estado (#87, #76)**: iconos específicos para sincronizando, problemas y sin configurar, y un glifo "todo sincronizado" cuando todo está al día.

### Corregido
- **Reintento ante fallos transitorios del llavero (#85)**: un error `Unavailable` o `Locked` del Secret Service ya no marca la cuenta como "credenciales rechazadas" (que bloqueaba los sync automáticos); ahora se reintenta en el siguiente disparador y solo `Missing` cuenta como fallo de credenciales.
- **Nombres de carpetas remotas con escapes (#88)**: los nombres con `%20` y similares devueltos por WebDAV se decodifican antes de mostrarse en el selector del wizard.
- **Ventana "Añadir cuenta" (#80)**: la ventana ya no se olvida al cerrar (no pierde lo tecleado), el título correcto es "Add Account" y el welcome no produce scrollbar.
- **Diálogos de quitar cuenta (#79)**: ambos dicen explícitamente que no se borran archivos.
- **Tooltip de fila (#78)**: el tooltip se pasa como cadena plana al builder (corrige el aviso de ruta).

### Cambiado
- **Plegado de `~` y wizard más ancho (#75)**: las rutas del home se pliegan (con tooltip del path absoluto) y la ventana de configuración pasa a 720px.
- **Aviso de carpeta ya sincronizada (#74)**: una línea: "This folder was synchronized before.".
- **Botón final del wizard (#73)**: el paso de carpetas cierra la configuración con "Finish Setup" (se elimina la página de resumen redundante).
- **Fila de carpeta más legible (#78)**: nombre en negrita y subtítulo "Synced in local {folder}" sin barra inicial.
- **Resumen de cuenta en dos líneas (#81)**: servidor en una línea, login y espacio usado en otra, con botón "Añadir carpeta" pill y acento.
- **Menú de bandeja más corto (#84)**: Open / Log / Quit; las acciones Settings y Pause Everything viven en la ventana.
- **Trazo de glifos de bandeja (#83)**: ancho 3 para legibilidad a tamaños de bandeja.
- **Nota de numeración**: v0.84.0 sigue la regla +0.02 (v0.82.0 colisionaba por otras vías); el tag v0.82.0 existe y no se reutiliza.

## [0.82.0] - 2026-08-19

### Corregido
- **Catálogo español completo (#57)**: todas las cadenas visibles de la app están traducidas al español. Un barrido del código contra el catálogo encontró tres grupos de huecos que caían a inglés en un sistema es_ES:
  - 23 cadenas sin entrada en el catálogo (wizard de configuración, "Conectar a OpenCloud", "Aceptar", "Papelera del servidor", tooltips del navegador, avisos de binarios ausentes, descripciones del About, etc.).
  - 17 cadenas CON entrada pero con traducción vacía (elementos del resolutor de conflictos "Refrescar/Recientes/Conflictos", opciones del guard de borrados, "Salir" del menú de bandeja, diálogo de quitar cuenta).
  - 10 cadenas de estado del scheduler que solo existían como entradas obsoletas (`#~`) heredadas del Python ("Sincronizando archivos…", "En pausa por batería", "La sincronización está en pausa", mensajes de espera…), muy visibles en el día a día.
- **Test de cobertura de traducciones (nuevo)**: `every_translatable_literal_has_a_spanish_translation` escanea todo `src/` extrayendo los literales `t("...")` (incluidas concatenaciones multilínea) y exige traducción no vacía para cada uno; cualquier cadena nueva sin traducir rompe el gate. Los tests que usaban la caída a inglés como fixture se actualizaron al comportamiento traducido real.
- **Nota de numeración**: v0.80.0 colisionaba con un tag histórico del fork y se salta (regla de colisiones ya aplicada en v0.62 y v0.72).

## [0.78.0] - 2026-08-19

### Corregido
- **Pausa ante credenciales rechazadas (#72)**: cuando el servidor rechaza las credenciales de una cuenta (app password revocada o caducada), la app deja de reintentar automáticamente. Hasta ahora los reintentos (retries del motor + intervalo remoto + inotify) seguían golpeando el servidor con una contraseña muerta hasta disparar su protección anti fuerza bruta (HTTP 429) y bloquear la cuenta de red. Ahora:
  - El scheduler arma una puerta de credenciales tras un resultado *AuthFailed*: los disparadores automáticos se encolan sin ejecutar ninguna corrida nueva; solo una sincronización manual (o "Iniciar sesión de nuevo") vuelve a intentar.
  - El estado de la cuenta y la bandeja muestran "Credenciales rechazadas: vuelve a iniciar sesión para reanudar la sincronización" de forma persistente (ya no vuelve al verde "Sincronizado" tras pausar/reanudar).
  - **"Iniciar sesión de nuevo" reanuda**: al guardar credenciales nuevas se levanta la puerta en todas las carpetas de la cuenta y se lanza una reconciliación manual inmediata; si la contraseña sigue siendo mala, la puerta se rearma con una única corrida fallida (sin bucle).
  - Una corrida con éxito (manual o automática) desarma la puerta y los disparadores automáticos vuelven a fluir.

## [0.76.0] - 2026-08-15

### Cambiado
- **Sin textos explicativos**: los tooltips y descripciones de grupo que solo repetían lo obvio desaparecen; filas y grupos con solo su título (los tooltips de acción se mantienen).

## [0.74.0] - 2026-08-15

### Cambiado
- **Textos explicativos en burbujas (#68)**: los subtítulos largos de las filas pasan a tooltips (una línea por fila); las acciones obvias (iniciar sesión de nuevo, quitar cuenta) pierden la explicación.
- **Vista de cuenta reordenada (#69)**: primero las carpetas, debajo el resumen unificado (icono verde, nombre del servidor, GB usados) con el botón Añadir carpeta, y debajo los ajustes de la cuenta. Sin avatar ni usuario en el resumen (viven en la barra lateral).
- **Agregar cuenta en el menú principal (#70)**: el botón + desaparece de la barra lateral; el menú hamburguesa abre el flujo (proveedor, servidor, credenciales, carpetas).
- **Ventana sin subtítulo (#71)**: fuera "Sincronización de archivos para GNOME"; el About describe "A lightweight desktop synchronizer for your files."

## [0.72.0] - 2026-08-15

### Cambiado
- **Icono de sincronizado en verde (#61/#62)**: la carpeta sincronizada muestra un check verde (color de éxito sobre el emblema ok); mientras sincroniza, solo se ve el spinner girando (fuera el emblema estático).
- **Fila de conexión en el panel (#60)**: un globo verde centrado junto al host del servidor (sin esquema) al pie de los ajustes de la cuenta.

## [0.68.0] - 2026-08-15

### Cambiado
- **Resumen de cuenta en texto plano (#65)**: avatar, nombre de usuario, luz de estado y espacio usado, sin fondo de botón; la luz se actualiza en vivo.
- **"Añadir carpeta" es un botón (#66)** junto al resumen; los botones "Sincronizar ahora" y "Pausar sincronización" desaparecen de la vista de cuenta (la sincronización es automática y pausar vive en la bandeja).
- **Panel de cuenta mínimo (#67)**: fuera el grupo Servidor y los interruptores de integración de escritorio (eliminados de toda la app); Conexión, Autenticación y Quitar cuenta con sus descripciones.
- **"Deletion Guard" traducido**: "Protección contra borrados" (tenía la cadena vacía en el catálogo).

## [0.66.0] - 2026-08-15

### Corregido
- **Sincronización al arrancar y al añadir carpetas**: cada carpeta pide una sincronización inicial al montar los watchers (y al añadirla en caliente), de modo que los árboles se comparan desde el primer momento; el estado "Aún no se ha sincronizado" ya no se queda pegado hasta una ejecución manual.
- **El botón "Ajustes de la cuenta" muestra icono Y texto**: un botón plano de etiqueta-o-icono solo renderiza uno; ahora lleva ambos.

### Cambiado
- **Panel de cuenta compacto**: solo servidor, conexión (proxy/certificados), iniciar sesión de nuevo y quitar cuenta. Las opciones de sincronización (disparadores, exclusiones, fiabilidad, guard de borrado, salida detallada) vuelven a Preferencias como página "Sincronización"; el desplegable deja de ser gigante.

## [0.64.0] - 2026-08-15

### Corregido
- **El botón "Ajustes de la cuenta" ya abre el panel (#63)**: la fila era una ActionRow suelta (fuera de una lista), que en producción no emitía `activated` al hacer clic físico aunque funcionaba programáticamente. Ahora es un `gtk4::Button` con `connect_clicked`, que recibe el clic de forma fiable y alterna el panel.

## [0.62.0] - 2026-08-15

### Corregido
- **El panel "Ajustes de la cuenta" ya se despliega (#63)**: el panel usaba un ScrolledWindow anidado cuyo layout podía colapsar al alternarlo; ahora es un Revealer (desliza hacia abajo) que arranca oculto y se abre/cierra de forma fiable al pulsar la fila.
- **El panel está traducido al español**: todas las etiquetas (Ajustes de la cuenta, Conexión, Servidor, proxy, certificados) están en el catálogo es_ES; se limpiaron msgids duplicados.

## [0.58.0] - 2026-08-15

### Corregido
- **"Sincronizado" ya no miente (#59)**: una carpeta que nunca ha completado una sincronización mostraba "Sincronizado" al quedarse inactiva. Ahora hay un estado "Aún no se ha sincronizado" (con su propia luz y etiqueta de bandeja) que es el estado inicial y el que se muestra hasta que una sincronización real tenga éxito; un fallo ya no vuelve a "Sincronizado".

### Cambiado
- **Tarjeta de cuenta simplificada**: la cabecera de la ventana principal muestra "Conectado" y el espacio usado, sin repetir usuario@servidor (eso vive en la barra lateral y en los ajustes de la cuenta).
- **Dominios sin esquema**: la barra lateral muestra el host del servidor sin `https://`.

## [0.56.0] - 2026-08-15

### Cambiado
- **Labels de inicio de sesión más claros**: el botón de la página de carpetas ahora dice "Iniciar sesión" en vez de "Revisar configuración"; en OpenCloud el campo de contraseña se llama "Token de aplicación" y muestra una burbuja de información explicando que el token se crea en la web del servidor (App Tokens) y que la contraseña de la cuenta no vale ahí.

## [0.54.0] - 2026-08-15

### Cambiado
- **Subtítulo genérico**: la app soporta OpenCloud y Nextcloud, así que la ventana ya no menciona solo Nextcloud; ahora dice "Sincronización de archivos para GNOME".

## [0.52.0] - 2026-08-15

Correcciones del panel de ajustes y de la carpeta remota OpenCloud.

### Corregido
- **El panel "Ajustes de la cuenta" se renderiza bien**: los grupos de preferencias se mostraban en un contenedor plano sin el estilo de AdwPreferencesPage, por lo que parecía roto; ahora viven en una página real dentro de un scroll.
- **La carpeta remota OpenCloud vuelve a funcionar**: al añadir la primera carpeta de una cuenta OpenCloud, el flujo de revisión descartaba el space id descubierto y guardaba la carpeta sin él, así que la carpeta remota no se creaba ni sincronizaba. El space id ahora se conserva en la carpeta nueva.

## [0.100.0] - 2026-08-15

Credenciales que sí se guardan: la app usa el llavero de la sesión.

### Corregido
- **Credenciales en el llavero de la sesión (#58)**: la app guardaba las contraseñas en la colección por defecto del Secret Service, que en GNOME puede ser un llavero separado que nunca se desbloquea; cada escritura fallaba con un error de bloqueo y ninguna cuenta podía sincronizar (avatares incluidos). Ahora se prefiere el llavero `login` (el que la sesión desbloquea al iniciar), con la colección por defecto como respaldo, y el borrado solo toca elementos desbloqueados. Verificado: la suite de credenciales vuelve a pasar (antes 2 tests fallaban con el llavero bloqueado).

## [0.90.0] - 2026-08-15

Ajustes separados: lo de cada cuenta, en la ventana principal; lo global, en Preferencias.

### Cambiado
- **Panel de ajustes por cuenta (#56)**: la ventana principal gana una fila "Ajustes de la cuenta" bajo las carpetas sincronizadas que despliega las preferencias propias de la cuenta: servidor, proxy y confianza TLS, opciones de sincronización (cambios locales/remotos, exclusiones, reintentos), integración de escritorio, guard de borrado, salida detallada, autenticación ("Sign in again") y eliminación de la cuenta.
- **Preferencias solo globales (#56)**: la vista de Preferencias queda con General (arranque, notificaciones, horario de silencio), Red (allowlist Wi-Fi, impacto de transferencia) y Avanzado (logging, umbral de tamaño, copia de seguridad).

### Corregido
- **El proxy y la confianza TLS sí llegan al motor (#56)**: la producción creaba los runtimes con una configuración de red por defecto, así que el proxy configurado nunca se aplicaba. Proxy y trust pasan a ser campos por cuenta (con el valor global como respaldo) y la red efectiva se plumba a cada ejecución del motor, refrescada en caliente al cambiar los ajustes.

## [0.80.0] - 2026-08-15

OpenCloud: las carpetas remotas ya se crean solas.

### Corregido
- **Las carpetas remotas de OpenCloud se crean antes de sincronizar (#55)**: configurar una carpeta cuyo subdirectorio remoto no existía fallaba en silencio (`opencloudcmd` no crea carpetas y el ensurer excluía OpenCloud). Verificado contra un servidor real: MKCOL sobre el árbol WebDAV de spaces responde 201, así que ahora el ensurer crea el subdirectorio segmento a segmento bajo el space (raíz del space = no-op), igual que hace para Nextcloud.

## [0.72.0] - 2026-08-15

Ronda de limpieza de interfaz tras el uso real de la v0.60.0.

### Corregido
- **Las pestañas de Preferencias ya se ven (#51)**: la barra inferior de páginas (General / Sincronización / Red / Avanzado) nunca se mostraba porque el ViewSwitcherBar quedaba sin `reveal`; General era la única página alcanzable. Ahora siempre está visible.
- **La flecha "volver" solo tiene sentido en Preferencias (#54)**: desaparece de la cabecera cuando la vista de sincronización está en primer plano y reaparece sobre los ajustes.

### Cambiado
- **Menos botones en la cabecera (#52)**: fuera el botón de pausa global añadido con la v0.60.0; pausar/reanudar todo queda en el menú de la bandeja, donde se pidió.
- **La app sigue siempre el tema del sistema (#53)**: eliminado el selector claro/oscuro/sistema del menú (círculos CSS) y el override de arranque; el esquema guardado en configuración queda inerte por compatibilidad.

## [0.60.0] - 2026-08-15

La release grande: quince issues en tres frentes (seguridad de datos, red y control, interfaz), resueltos en paralelo.

### Seguridad de datos
- **Avisos bloqueantes antes de la primera sincronización (#35)**: cuando la carpeta local y la remota tienen datos a la vez, un diálogo bloqueante explica la fusión y los conflictos potenciales antes de arrancar. Las carpetas que ya estuvieron sincronizadas (detectadas por sus ficheros journal `.sync*`/`.db`) piden confirmación siempre, y los artefactos ocultos viejos se mandan a la papelera en vez de acumularse ("Start Fresh" frente a "Keep Synchronization History").
- **Nunca dos syncs solapadas (#35)**: el permiso de sincronización rechaza carreras sobre la misma carpeta o padre/hijo (rutas canónicas) y un escaneo de `/proc` detecta un motor externo (nextcloudcmd/opencloudcmd) corriendo sobre la misma carpeta antes de arrancar.
- **Confirmación por tamaño (#36)**: ajuste nuevo (Synchronization) con umbral en MiB (500 por defecto, 0 lo desactiva); la primera sincronización estima el tamaño remoto (PROPFIND con getcontentlength; OpenCloud por quota del space) y pide confirmación por encima del umbral, recordándolo por carpeta.
- **Restaurar desde la papelera del servidor (#38)**: el diálogo de revisión de borrados gana "Restore from server trash", que lista la papelera WebDAV de Nextcloud (nombre, ubicación original, fecha) y restaura con MOVE al endpoint restore (oculto en OpenCloud, sin papelera documentada).
- **Cambios pendientes antes de sincronizar (#46)**: nueva entrada por carpeta que muestra el diff local contra el journal (nuevos/modificados/borrados, acotado a 50 con contador), calculado fuera del hilo de UI.

### Red y control
- **Menor impacto de transferencia (#39)**: ajuste nuevo que lanza el motor con `ionice -c 3` + `nice -n 10` cuando existen en el sistema; documentado como prioridad, no límite de velocidad.
- **Redes con límite de datos (#40)**: el planificador bloquea las carreras automáticas en conexiones medidas (NetworkMonitor de GLib); las manuales pasan siempre, y al salir de la red medida el trabajo pendiente se relanza.
- **Solo en redes Wi-Fi elegidas (#41)**: lista de SSIDs permitidos (coma separada); una red fuera de la lista pausa la sincronización como si estuviera offline, y se reevalúa en cada cambio de red.
- **Horario de silencio (#45)**: ventana diaria HH:MM (soporta cruce de medianoche) durante la cual no arrancan carreras nuevas; las en curso terminan.
- **Pausar todo (#42)**: botón en la cabecera y entrada "Pausar todo"/"Reanudar todo" en el menú del tray que conmutan la pausa de todas las cuentas a la vez, con icono y etiqueta siguiendo el estado.
- **Copia de seguridad de la configuración (#47)**: exportar (cuentas, carpetas, preferencias a JSON) e importar con validación por el mismo loader y reemplazo atómico, en la página Avanzado; los secretos del llavero nunca viajan en el fichero.

### Interfaz
- **Cambiar de cuenta cambia la vista (#49)**: la lista lateral ahora responde a la selección (antes la vista solo se presentaba al arranque) y mantiene el resaltado de la cuenta activa al refrescar.
- **Al quitar carpeta, a la papelera (#37)**: diálogo con "Move Folder to Trash" (papelera del sistema vía GIO) o "Keep Folder" para solo desconfigurar.
- **Tamaño local por carpeta (#43)**: cada fila muestra su tamaño en disco ("12.4 GiB local"), medido fuera del hilo de UI y refrescado al terminar cada sincronización.
- **Emblema de estado en el gestor de ficheros (#44)**: las carpetas sincronizadas llevan emblema según su estado (sincronizando, error, pausada, correcto) vía metadatos gvfs; verificado contra el daemon real (nota: dos de los emblemas no existen aún en Adwaita, documentado).
- **Avatar de la cuenta (#50)**: la tarjeta de cuenta y la barra lateral muestran la foto del usuario (Nextcloud `/avatar`, OpenCloud Graph), con caché en disco y placeholder de iniciales.

## [0.50.0] - 2026-08-15

OpenCloud verificado contra un servidor real: LibreGraph sustituye al raíz WebDAV.

### Corregido
- **Validación y descubrimiento OpenCloud sobre LibreGraph (#48)**: verificado contra un despliegue real de OpenCloud, el raíz de spaces WebDAV responde 405 a PROPFIND, así que la validación de v0.40.0 no funcionaba en la práctica. La validación ahora lee `GET /graph/v1.0/me` (que además devuelve el nombre para mostrar) y el listado de spaces lee `GET /graph/v1.0/drives`: se conservan el space personal propio y los de proyecto, y se excluyen los personales de otros usuarios y el agregado virtual de compartidos. El probe del primer sync mantiene el PROPFIND sobre la URL concreta del space (responde 207).

## [0.40.0] - 2026-08-15

OpenCloud sync deja de ser una suposición: la autenticación se verifica contra el endpoint documentado del servidor.

### Añadido
- **Validación de credenciales OpenCloud (#48)**: username + app token se validan con un PROPFIND sobre `/remote.php/dav/spaces/` (el punto de entrada WebDAV que la documentación de OpenCloud define para clientes externos, `Basic user:app-token`). Un token malo o expirado se rechaza con el mismo error de credenciales que Nextcloud; el fallback anterior usaba el endpoint OCS de Nextcloud, que los servidores OpenCloud no exponen.
- **Listado nativo de spaces (#48)**: el asistente descubre los spaces con un PROPFIND Depth-1 sobre el mismo árbol WebDAV (id = último segmento del href, nombre = `<d:displayname>`), sin depender de `opencloudcmd` para el descubrimiento. El modo query del CLI queda como fallback.
- **Probe del space para el primer sync (#48)**: el diálogo de confirmación del primer sync sondea la raíz del space (no la ruta `files/` de Nextcloud, inexistente en OpenCloud), así que avisa correctamente de espacios remotos no vacíos.

## [0.30.0] - 2026-08-14

Corrección del selector de tema para que coincida con el patrón de GNOME Text Editor.

### Cambiado
- **Selector de tema rediseñado (#27)**: ahora coincide con el patrón de **GNOME Text Editor**. Círculos de 44px sólidos, sistema partido diagonalmente (blanco arriba-izquierda / negro abajo-derecha), claro y oscuro como círculos sólidos, anillo de acento en el seleccionado y check como badge en la esquina inferior derecha.

## [0.20.0] - 2026-08-14

Iteración de estabilidad y usabilidad: cierre a bandeja, ventana de actividad legible, selector de tema más grande, renombrado de menús, setup sin ventana estirada, revocación de app passwords y notificaciones del servidor. Repo renombrado a `gnacho/nextsync`.

### Añadido
- **Notificaciones del servidor (#31)**: nueva opción en Ajustes → General que muestra las notificaciones propias del servidor (compartidos, comentarios, menciones) como notificaciones de escritorio. Consulta vía API OCS de notificaciones con deduplicación y primer fetch silencioso para no spamear el historial.
- **Revocación de app password al quitar cuenta (#28)**: al eliminar una cuenta se revoca el app password en el servidor (`DELETE /ocs/v2.php/core/apppassword`) y se limpia la entrada del llavero (keyring), best-effort para no bloquear la eliminación local si el servidor no responde.

### Cambiado
- **Cerrar la ventana minimiza a bandeja (#34)**: cerrar la ventana principal ya no cierra la app; queda en el systray y el cierre real se hace desde el item Quit del tray. Si no hay tray disponible, mantener el comportamiento anterior.
- **Selector de tema más grande (#27)**: los círculos claro/oscuro/auto del selector de tema pasan de 26px a 34px, manteniendo el área táctil.
- **Item del systray "Log" (#32)**: el menú del tray renombra "Sync Activity and Conflicts…" a "Log" (Registro), con msgid separado para no tocar el título de la ventana.
- **Ventana de actividad/conflictos legible (#33)**: las líneas del registro muestran `login@servidor · ruta local` en vez de IDs opacos, mejor reparto del espacio horizontal y filas de conflictos adaptables a ventanas estrechas.
- **URL de login del flujo de navegador truncada (#29)**: el label de la URL de login se muestra truncado con "…" para que la ventana del asistente no se estire; la URL completa sigue copiable y seleccionable.

### Repositorio
- Renombrado `gnacho/nextsync-rs` → `gnacho/nextsync`; todas las referencias (código, README, PKGBUILD, plan) actualizadas. El nombre antiguo redirige automáticamente.

## [0.10.0] - 2026-08-14

- Selector de tema claro/oscuro/auto dentro del menú con círculos CSS, e integraciones de escritorio restauradas (#25).

## [0.9.0] - 2026-08-14

- Tarjeta de resumen de cuenta, notificaciones de escritorio, selector de tema y flecha de volver estándar (#20-#23).

## [0.8.0] - 2026-08-14

- Ajustes simplificados y tema sistema/claro/oscuro (#17-#18).

## [0.7.0] - 2026-08-14

- Hot refresh de carpetas, creación de carpeta remota (MKCOL) y eliminación de la ventana de log (#13-#15).

## [0.6.0] - 2026-08-14

- Ajustes in-app, flujo de login con navegador v2 e interop de llavero con la app Python (#9-#12).

## [0.5.0] - 2026-08-14

- "Sign in again", fix de SIGILL y cableado del core (#1).

## [0.2.0] - 2026-08-13

- Primera release del rewrite en Rust (GTK4/libadwaita): cuentas, carpetas, sincronización vía nextcloudcmd, bandeja, ajustes y asistente de configuración.
