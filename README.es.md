<div align="center">
  <img src="landing/assets/icon.svg" width="96" alt="Icono de NextSync">
  <h1>NextSync</h1>
  <p><strong>Tus archivos, en local.<br>Cualquier servidor, en sincronía.</strong></p>
  <p>Un cliente de escritorio para GNOME que mantiene un espejo local completo de tus cuentas Nextcloud y OpenCloud, movido por un único binario Rust que habla con el servidor directamente. Sin telemetría, sin suscripciones, sin nada más que instalar.</p>
  <p>
    <a href="https://nextsync.cloudless.club/#features"><img src="https://img.shields.io/badge/Ver_todas_las_caracter%C3%ADsticas-1a5fb4?style=for-the-badge" alt="Ver todas las características en la web"></a>
    <a href="https://github.com/gnacho/nextsync/releases/latest"><img src="https://img.shields.io/badge/Descargar_la_%C3%BAltima-15161a?style=for-the-badge" alt="Descargar la última versión"></a>
  </p>
  <p>
    <a href="https://nextsync.cloudless.club/">Web</a>
    ·
    <a href="https://github.com/gnacho/nextsync/releases">Versiones</a>
    ·
    <a href="https://github.com/gnacho/nextsync/issues">Incidencias</a>
    ·
    <a href="CHANGELOG.md">Cambios</a>
  </p>
  <p>
    <a href="README.md">English</a>
    ·
    <a href="README.es.md">Español</a>
  </p>
  <p>
    <a href="https://github.com/gnacho/nextsync/actions/workflows/ci.yml"><img src="https://github.com/gnacho/nextsync/actions/workflows/ci.yml/badge.svg" alt="Estado de CI"></a>
    <img src="https://img.shields.io/badge/version-0.44.24-blue?style=flat-square" alt="Versión 0.44.24">
    <img src="https://img.shields.io/badge/license-GPL--3.0%2B-informational?style=flat-square" alt="GNU GPL v3 o posterior">
  </p>
</div>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="landing/assets/shots/main-es-dark.webp">
    <img src="landing/assets/shots/main-es-light.webp" width="820" alt="Ventana principal de NextSync: cuentas a la izquierda, filas de estado de carpetas con progreso de sincronización en vivo a la derecha">
  </picture>
</p>

## Qué te llevas

- **Varias cuentas, varias carpetas.** Cada carpeta guarda su ruta remota o su espacio de OpenCloud, su estado y sus disparadores, y una misma cuenta puede apuntar a Nextcloud o a OpenCloud.
- **Un motor de sincronización propio.** Escrito en Rust y ejecutado dentro del proceso de la app, hablando WebDAV con el servidor y con su propio journal. Subida por trozos en Nextcloud, TUS en OpenCloud y transferencias interrumpidas que se reanudan donde se quedaron.
- **Detección de cambios que no hace ruido.** Los cambios locales llegan por inotify con coalescencia de eventos, los remotos por `notify_push` o por un intervalo de sondeo, y una única cola por cuenta los agrupa. La carpeta cuyo ETag no ha cambiado se salta, y ese ETag sobrevive a los reinicios.
- **Conflictos que resuelves en la app.** Te quedas con la copia local o con la remota, archivo por archivo o en bloque, sin abrir una terminal.
- **Guardia de borrados.** Un borrado masivo local se detiene antes de llegar al servidor y te pregunta, agrupado por carpeta de primer nivel. Los clientes oficiales de línea de comandos no preguntan en modo no interactivo.
- **Un icono de bandeja que dice la verdad.** Sincronizado, sincronizando, en pausa, sin conexión o necesita atención, con un menú para abrir la app, leer el registro o salir. Cerrar la ventana lo deja todo funcionando. La interfaz está en español, inglés, alemán, francés, italiano, portugués de Brasil, ruso, chino simplificado, japonés, neerlandés, polaco, checo y sueco.
- **Los fallos esperan en vez de encadenarse.** Si el servidor deja de responder, la cuenta pasa a sin conexión y NextSync la sigue sondeando hasta que vuelve. Las credenciales rechazadas ponen la cuenta en pausa para las sincronizaciones automáticas, y un llavero bloqueado reintenta con un límite acotado.
- **Credenciales en el llavero.** Login Flow v2 en el navegador para Nextcloud, contraseña de aplicación para OpenCloud y secretos en el Secret Service. Nada sale de tu máquina salvo el tráfico de sincronización con tu propio servidor.

<div align="center">
  <p><strong>El recorrido completo está en la web</strong>: cada función con detalle, capturas reales en los dos temas y los dos idiomas, y una comparativa cara a cara con los clientes oficiales.</p>
  <p><a href="https://nextsync.cloudless.club/#features">Ver todas las características</a> · <a href="https://nextsync.cloudless.club/#compare">Comparar con los clientes oficiales</a> · <a href="https://nextsync.cloudless.club/#shots">Capturas</a></p>
</div>

## Por qué existe

NextSync empezó siendo [nextsync-py](https://github.com/gnacho/nextsync-py), una pequeña app en Python y GTK que envolvía el motor oficial de línea de comandos de Nextcloud en una experiencia de escritorio de verdad. Funcionaba lo bastante bien como para correr cada día, pero todo pagaba el peaje de Python: un intérprete que llevar encima, un arranque que esperar y tipado dinámico que convertía los errores de lifetime de GObject en sorpresas en tiempo de ejecución en vez de en errores de compilación.

La reescritura en Rust llegó por razones prácticas. Quería varias cuentas y varios proveedores en una sola app, un único binario pequeño y un código donde los callbacks asíncronos y los lifetimes de GObject no puedan morder en tiempo de ejecución. La filosofía del envoltorio siguió intacta y la capa de escritorio se reconstruyó por el camino.

## Proveedores

| Proveedor | Motor | Inicio de sesión |
|---|---|---|
| Nextcloud | Nativo, en proceso | Login Flow v2 en el navegador, o contraseña de aplicación |
| OpenCloud | Nativo, en proceso | Contraseña de aplicación desde la web del servidor |

Los dos proveedores pasan por el mismo motor, así que añadir uno nuevo es escribir una capa pequeña que encaja en él. El motor nativo es el único: no hay interruptor por carpeta ni cliente externo que instalar. Las notificaciones push del servidor (`notify_push`) aplican a Nextcloud, y las cuentas sin push recurren a un intervalo de sondeo.

## Instalación

### Arch, CachyOS y derivadas

Descarga el `.pkg.tar.zst` de la [última versión](https://github.com/gnacho/nextsync/releases/latest) e instálalo:

```bash
sudo pacman -U nextsync-<version>-1-x86_64.pkg.tar.zst
```

El paquete depende de `gtk4` y `libadwaita` y trae su propio motor de sincronización.

### Flatpak

Cualquier distribución con Flatpak puede instalar el bundle que se publica con cada versión:

```bash
flatpak install --user nextsync-<version>-x86_64.flatpak
flatpak run io.github.gnacho.nextsync
```

El bundle lleva dentro su propio GTK y su propia libadwaita, así que la versión de la distribución da igual. Todavía no está en Flathub. El icono de bandeja necesita un host StatusNotifier, que en GNOME significa una extensión de AppIndicator.

### Desde el código fuente

Necesitas Rust (cargo) más los paquetes de desarrollo de GTK 4 y libadwaita:

```bash
git clone https://github.com/gnacho/nextsync
cd nextsync
cargo build --release
```

El binario queda en `target/release/nextsync`. Se incluye un `PKGBUILD` por si prefieres generar el paquete completo con `makepkg` en una distribución tipo Arch.

## Primer arranque

1. Añade una cuenta: dirección del servidor y login con el navegador (Login Flow v2 de Nextcloud) o contraseña de aplicación (OpenCloud).
2. Añade carpetas: elige una carpeta local y su correspondencia en el servidor. En cuentas Nextcloud el selector lista tus carpetas existentes, en OpenCloud se escribe la ruta a mano.
3. Si la carpeta local ya tenía ficheros o una sincronización anterior, NextSync muestra lo que va a pasar antes de tocar nada.
4. A partir de ahí sincroniza con los cambios, por calendario y con los push del servidor. Cierra la ventana, la bandeja sigue trabajando.

## Limitaciones

NextSync mantiene espejos locales completos, y esa decisión tiene consecuencias:

- **Sin sistema de archivos virtual.** Los ficheros se descargan siempre enteros. No hay modo solo en línea ni descarga bajo demanda.
- **Sin cifrado cliente-servidor.** Si tus carpetas cifradas en el servidor dependen del cliente oficial para descifrar, aquí no se sincronizarán.
- **Sin límites de ancho de banda.** No hay tope de subida ni de bajada, solo la opción de bajo impacto que baja la prioridad del proceso.

## Los borrados viajan en ambos sentidos

La sincronización también replica borrados. Si una carpeta desaparece en local, desaparece en el servidor, y al revés. Guarda una copia de seguridad independiente de lo que sea importante y nunca apuntes un segundo motor de sincronización a la misma carpeta local. La revisión de borrados frena los desastres evidentes, pero una revisión no es una copia de seguridad.

## Ficheros en disco

| Qué | Dónde |
|---|---|
| Configuración | `~/.config/nextsync/` |
| Estado, registros, avatares | `~/.local/state/nextsync/` |
| Credenciales | Llavero de GNOME (Secret Service) |

## Desarrollo

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

La batería cubre configuración, credenciales, planificador, motor de sincronización, protocolo push, revisión de borrados y lógica de interfaz, con tests de humo GTK que toleran entornos sin pantalla. CI ejecuta las mismas comprobaciones más un test de paridad i18n que falla si un catálogo está desfasado o a alguna cadena de la interfaz le falta su traducción, y un job de cobertura.

Más en [CONTRIBUTING.md](CONTRIBUTING.md), [SECURITY.md](SECURITY.md) y el [CHANGELOG](CHANGELOG.md).

---

<p align="center"><sub>
Nextcloud es una marca registrada de Nextcloud GmbH. OpenCloud es un producto del Heinlein Group. NextSync es un proyecto independiente y no oficial, sin afiliación, patrocinio ni respaldo de ninguna de las dos compañías.
</sub></p>
