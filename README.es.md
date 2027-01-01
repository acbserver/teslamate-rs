<div align="center">

<img src="web/public/favicon.svg" width="64" height="64" alt="TeslaMate-RS" />

# TeslaMate-RS

**Sustituto ultraligero en un solo binario de Rust para [TeslaMate](https://github.com/teslamate-org/teslamate)** — elimina la VM BEAM de Elixir, Phoenix LiveView y el contenedor externo de Grafana (**`4.1 MB` de RAM en reposo**, **binario de `~7.8–10 MB`**) manteniendo una compatibilidad **100 % bidireccional** con el esquema oficial de PostgreSQL (`public.schema_migrations`) y los `private.tokens` cifrados (`AES.GCM.V1`).

[English](README.md) | [简体中文](README.zh-CN.md) | **Español**

[Por qué TeslaMate-RS](#por-qué-teslamate-rs) · [Rendimiento](#por-qué-es-tan-rápido) · [Capturas](#capturas-y-galería-de-temas) · [Funciones](#funciones-principales) · [Migración en 30 s](#migración-sin-pérdidas-en-30-segundos-reversión-instantánea) · [Instalación](#opciones-de-despliegue) · [API y variables](#principales-endpoints-de-la-api-http) · [FAQ](#faq) · [Seguridad](#seguridad-y-verificación-de-confianza-cero) · [Arquitectura](#arquitectura-y-principio-de-funcionamiento)

[![CI](https://github.com/elvin-li/teslamate-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/elvin-li/teslamate-rs/actions/workflows/ci.yml)
[![Release Containers & HA Add-on](https://github.com/elvin-li/teslamate-rs/actions/workflows/release-addon.yml/badge.svg)](https://github.com/elvin-li/teslamate-rs/actions/workflows/release-addon.yml)
[![Release](https://img.shields.io/github/v/release/elvin-li/teslamate-rs?color=blue)](https://github.com/elvin-li/teslamate-rs/releases/latest)
[![Stars](https://img.shields.io/github/stars/elvin-li/teslamate-rs?style=flat)](https://github.com/elvin-li/teslamate-rs/stargazers)
[![License: AGPL-3.0-or-later](https://img.shields.io/badge/license-AGPL--3.0--or--later-orange)](LICENSE)
[![Rust Edition 2024](https://img.shields.io/badge/rust-edition%202024-000000?logo=rust)](Cargo.toml)

[![Add Home Assistant Add-on Repository](https://my.home-assistant.io/badges/supervisor_add_addon_repository.svg)](https://my.home-assistant.io/redirect/supervisor_add_addon_repository/?repository_url=https%3A%2F%2Fgithub.com%2Felvin-li%2Fteslamate-rs)

<br />

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/overview-dark-ocean.webp" />
  <img src="docs/screenshots/overview-light.webp" alt="Panel de resumen de TeslaMate-RS" width="100%" />
</picture>

</div>

---

## ¿Por qué TeslaMate-RS?

- **Funciona en cualquier sitio (`4.1 MB` de RAM en reposo)**: va sobrado en un Raspberry Pi Zero 2 W, un VPS en la nube de `512 MB`, un Home Assistant Green o un NAS junto a `PostgreSQL 15–19`, sustituyendo los `~550–650 MB` de los contenedores BEAM + Grafana.
- **Cockpit de un solo binario, sin Grafana**: los **25 paneles oficiales integrados de TeslaMate** (incluido el de **presión de neumáticos**), un **informe mensual** nativo, **exportaciones GPX 1.1 / CSV** y **tarifas de geocercas por franjas horarias (TOU)** se compilan directamente en un único binario.
- **Migración directa sin volver a iniciar sesión**: apunta TeslaMate-RS a tu base de datos PostgreSQL y `ENCRYPTION_KEY` existentes. Tus `109` migraciones de Ecto, trayectos, cargas y tokens OAuth `AES.GCM.V1` se cargan de inmediato — y puedes volver a TeslaMate oficial en cualquier momento.
- **Anti-descarga parásita y telemetría sin pérdidas**: una máquina de estados en funciones puras nunca despierta un coche dormido, descodifica ambos tipos de frames del WebSocket de Tesla Streaming (**Texto y Binario**) y lee teselas de elevación SRTM `.hgt` en caché con desplazamientos en disco de `8 bytes`.

---

## TeslaMate oficial frente a TeslaMate-RS (`v0.9.15`)

Verificado contra una base de datos PostgreSQL de producción (`11,27 M+` de filas en `positions`, `4,4 M+` de filas en una ventana de 1 año):

| Dimensión | TeslaMate oficial (Elixir + Grafana) | TeslaMate-RS (`v0.9.15`) |
| --- | --- | --- |
| **Tiempo de ejecución y binario** | VM BEAM de Elixir + Phoenix + contenedor externo de Grafana | Binario estático de **`~7,8 MB`** en macOS / **`~8,4–10,0 MiB`** en Linux (`rustls`, cero OpenSSL, Tokio de 2 workers con pila de `512 KiB`) |
| **Stack y tamaño del frontend** | Phoenix LiveView + Grafana independiente (`~300 MB+`) | SPA **Preact 10 + Bulma 1.0 (PurgeCSS) + ECharts 6 + Leaflet 1.9** embebida con Brotli-11 en tiempo de compilación (**`452,9 KiB`**, `463 787 bytes`, ECharts 6 con carga diferida + Leaflet 1.9 fragmentado) |
| **Huella de memoria** | `~550–650 MB` RSS entre contenedores | **`4,1 MB`** en reposo / **`11,0 MB`** con carga intensa de paneles de 1 año (medido con `vmmap`) |
| **Conexiones BD en reposo** | Pools de conexión persistentes de BEAM/Grafana | Pool PG **que escala a cero** (`min_connections = 0`, `idle_timeout = 60s` → **`0`** conexiones activas mientras duerme) |
| **IOPS de escritura en disco** | Inserciones en `positions` por cada frame | Micro-lotes **`UNNEST`** de `PositionBatcher` (15 frames / 5 s / cambio de estado / `SIGTERM` → **`85 %+` menos transacciones de escritura**) |
| **Velocidad de analítica de 1 año** | SQL panel a panel de Grafana (`12 358 ms` en Detalles de trayectos de 1 año) | Motor integrado con `BEGIN TRANSACTION READ ONLY` + `ETag`/gzip (`124 ms` en Detalles de trayectos de 1 año, `135 ms` en Estadísticas de trayectos, `136 ms` en Autonomía estimada, **`1,1 ms`** en caché) |
| **PostgreSQL y esquema** | PG 15–17 (`public.schema_migrations` + `AES.GCM.V1`) | **PG 15–19** (`109` migraciones de Ecto directamente, cero `_sqlx_migrations`, solo `14` tablas auxiliares `tm_*` aditivas: `7` en `public` + `7` en `private`; cero inicios de sesión de nuevo) |
| **Interfaz, temas y tarifas** | Interfaz de Grafana solo en inglés, precios de geocerca planos | **Inglés / 简体中文 / Español**, **6 temas Claro + Oscuro**, **3 niveles de densidad** (`Compacto` / `Cómodo` / `Texto grande`), **tarifas TOU**, **estado MQTT/HA en directo**, **exportación GPX/CSV**, **módulos de funciones activables** (Cronología 24 h, Viajes, Resumen del año, Tarjetas PNG para compartir, Colapso de re-aparcado, MCP de solo lectura, Web Push en Rust puro, Tokens multidispositivo) |

### ¿Por qué es tan rápido?

| Analítica de 1 año **`~100×`** más rápida | **`~130×+`** menos RAM en reposo | **`85 %+`** menos escrituras a disco | **`0`** conexiones BD en reposo |
| :---: | :---: | :---: | :---: |
| **`124 ms`** en frío (`1,1 ms` en caché)<br />frente a `12 358 ms` (`4,4 M+` de puntos) | **`4,1 MB`** en reposo · **`11,0 MB`** con carga de 1 año<br />frente a `~550–650 MB` de BEAM + Grafana | Micro-lotes **`UNNEST`** de `PositionBatcher`<br />(15 frames / 5 s / cambio de estado / `SIGTERM`) | `min_connections = 0`, `idle_timeout = 60s`<br />+ **`0 B`** en el heap de SRTM (búsquedas de disco de `8 B`) |

```text
Latencia de la consulta de detalles de trayectos de 1 año (4,4 M+ filas de posiciones)
  TeslaMate oficial + Grafana     ████████████████████  12 358 ms
  TeslaMate-RS (consulta en frío) ▏                       124 ms  (~100x más rápido; Estadísticas de trayectos 135 ms, Autonomía estimada 136 ms)
  TeslaMate-RS (acierto de caché ETag) ▏                  1,1 ms  (304 Not Modified)

Memoria residente de la aplicación (excluyendo PostgreSQL)
  BEAM oficial + Grafana          ████████████████████   ~600 MB  (~550-650 MB)
  TeslaMate-RS (carga 1a intensa) ▍                      11,0 MB  (~50-60x más pequeña)
  TeslaMate-RS (en reposo)        ▏                       4,1 MB  (~130x+ más pequeña)

Payload del frontend (comprimido)
  Grafana + assets de Phoenix     ████████████████████  ~300 MB+
  SPA Brotli-11 de TeslaMate-RS   ▏                     452,9 KiB  (ECharts 6 con carga diferida + Leaflet 1.9 Canvas fragmentado)
```

No hay magia: simplemente hay menos sobrecarga en cada ruta:
- **Cero saltos de IPC y serialización**: las consultas se ejecutan in-process dentro de `BEGIN TRANSACTION READ ONLY` con muestreo en el servidor y cuantiles móviles de una sola ordenación, en lugar de pasar JSON por Phoenix → HTTP → Grafana → Navegador.
- **Streaming y caché sin copias**: `ETag` monotónico + `304 Not Modified` + caché singleflight de `GrafanaStore` en sitio sirven aperturas repetidas de paneles en **`1,1 ms`**, mientras el frontend Brotli-11 de `452,9 KiB` fragmenta el CSS/JS de Leaflet y evita analizar los pesados bundles de ECharts y Leaflet hasta que un gráfico o mapa entra en el viewport.
- **Escrituras por lotes (`85 %+` menos transacciones)**: `PositionBatcher` fusiona frames de alta frecuencia en inserciones de matriz `UNNEST` únicas en lugar de una transacción de PostgreSQL por segundo, preservando las tarjetas SD y la resistencia de los SSD.
- **Escala a cero y tiempo de ejecución acotado**: un runtime de Tokio fijo de 2 workers (pila de `512 KiB`) y `rustls` (cero OpenSSL) permiten que `min_connections = 0` reduzca las conexiones a la base de datos a `0` cuando el coche duerme.
- **Elevación SRTM sin heap**: desplazamientos de archivo de `8 bytes` con `read_exact_at` leen teselas de elevación `.hgt` en caché directamente del disco sin cargar en RAM rejillas de terreno de varios megabytes.

---

## Capturas y galería de temas

Además del tema claro **Classic Blue (`default`)** y el tema oscuro **Sea Salt Mist (`ocean`)** mostrados en la vista previa principal, TeslaMate-RS incluye **6 paletas seleccionadas Claro + Oscuro** (12 combinaciones) y **3 modos tipográficos/densidad**:

<table>
  <tr>
    <td align="center" width="50%">
      <strong>Titanio pulido (Brushed Titanium) · Oscuro</strong><br /><br />
      <img src="docs/screenshots/overview-dark-graphite.webp" alt="Resumen en Titanio pulido oscuro" width="100%" />
    </td>
    <td align="center" width="50%">
      <strong>Bruma salina (Sea Salt Mist) · Oscuro</strong><br /><br />
      <img src="docs/screenshots/overview-dark-ocean.webp" alt="Resumen en Bruma salina oscuro" width="100%" />
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <strong>Menta matcha (Matcha Mint) · Oscuro</strong><br /><br />
      <img src="docs/screenshots/overview-dark-forest.webp" alt="Resumen en Menta matcha oscuro" width="100%" />
    </td>
    <td align="center" width="50%">
      <strong>Macaron de melocotón (Peach Macaron) · Claro</strong><br /><br />
      <img src="docs/screenshots/overview-light-sunset.webp" alt="Resumen en Macaron de melocotón claro" width="100%" />
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <strong>Macaron de lavanda (Macaron Lavender) · Claro</strong><br /><br />
      <img src="docs/screenshots/overview-light-lavender.webp" alt="Resumen en Macaron de lavanda claro" width="100%" />
    </td>
    <td align="center" width="50%">
      <strong>Analítica de presión de neumáticos (panel 25)</strong><br /><br />
      <img src="docs/screenshots/tire-pressure.webp" alt="Panel de presión de neumáticos" width="100%" />
    </td>
  </tr>
</table>

<table>
  <tr>
    <td align="center" width="50%">
      <strong>Salud de la batería y degradación de capacidad</strong><br /><br />
      <img src="docs/screenshots/battery-health.webp" alt="Panel de salud de la batería" width="100%" />
    </td>
    <td align="center" width="50%">
      <strong>Información de la base de datos (tamaños, recuentos e índices)</strong><br /><br />
      <img src="docs/screenshots/database-info.webp" alt="Panel de información de la base de datos" width="100%" />
    </td>
  </tr>
  <tr>
    <td align="center" width="72%">
      <strong>6 muestras de temas y 3 modos de densidad de diseño</strong><br /><br />
      <img src="docs/screenshots/settings-themes.webp" alt="Paleta de temas y ajustes de densidad" width="100%" />
    </td>
    <td align="center" width="28%">
      <strong>Cockpit móvil (390×844)</strong><br /><br />
      <img src="docs/screenshots/mobile-overview.webp" alt="Resumen móvil 390x844" width="100%" />
    </td>
  </tr>
</table>

---

## Funciones principales

### 1. Cockpit web integrado y los 25 paneles oficiales
- **Sin Grafana externo**: ejecuta los **25 paneles oficiales de Grafana de TeslaMate en JSON** (incluido el de **presión de neumáticos**, `teslamate-tire-pressure`) más un **informe mensual** nativo directamente contra PostgreSQL dentro de transacciones de solo lectura, y permite importar paneles de Grafana personalizados pegando JSON sin procesar en **Ajustes → Avanzado**.
- **Dos modos de navegación y 3 escalas de densidad**: alterna entre la **barra lateral plegable** (**23** paneles analíticos/sistema en la barra lateral más **2** vistas internas/informe — **25** paneles oficiales a un clic) y la **barra de navegación clásica superior**, y elige legibilidad **Compacta**, **Cómoda** o de **Texto grande**.
- **Telemetría interactiva y paradas de carga en viajes**: tarjeta de vehículo en directo por WebSocket (`ws/live`) con lectura de TPMS de 4 neumáticos centrada, proyección de autonomía, depurador de telemetría **ECharts 6 + Leaflet Canvas** sincronizado en Detalles de trayecto (`Agregado del período` o `Trayecto único`), chinchetas de parada de carga `⚡` en el mapa de **Viajes** y edición en línea de coste/kWh por sesión en Cargas.

<details>
<summary><strong>Los 25 paneles oficiales integrados + informe mensual (haz clic para expandir)</strong></summary>

| Grupo | Paneles (`dashboards_builtin/`) | UID |
| --- | --- | --- |
| **Panel e informes** | Informe mensual (integrado), Inicio (`internal/home.json`) | `monthly-report`, `be2m9kga7b8qoc` |
| **En directo y conducción** | Resumen (`overview.json`) | `kOuP_Fggz` |
| | Trayectos (`drives.json`) | `Y8upc6ZRk` |
| | Estadísticas de trayectos (`drive-stats.json`) | `_7WkNSyWk` |
| | Viajes (`trip.json`, con paradas de carga `⚡`) | `FkUpJpQZk` |
| | Cronología de eventos (`timeline.json`) | `SUBgwtigz` |
| | Estadísticas de estados (`states.json`) | `xo4BNRkZz` |
| | Detalles del trayecto (`internal/drive-details.json`) | `zm7wN6Zgz` |
| **Carga y batería** | Salud y degradación de la batería (`battery-health.json`) | `jchmRiqUfXgTM` |
| | Nivel de carga (`charge-level.json`) | `WopVO_mgz` |
| | Cargas (`charges.json`) | `TSmNYvRRk` |
| | Estadísticas de carga (`charging-stats.json`) | `-pkIkhmRz` |
| | Descarga en reposo (`vampire-drain.json`) | `zhHx2Fggk` |
| | Autonomía estimada al 100 % (`projected-range.json`) | `riqUfXgRz` |
| | Detalles de la carga (`internal/charge-details.json`) | `BHhxFeZRz` |
| **Eficiencia y lugares** | Temperatura y eficiencia (`efficiency.json`) | `fu4SiQgWz` |
| | Estadísticas de temperatura (`temperatures.json`) | `teslamate-temperatures` |
| | Presión de neumáticos (`tire-pressure.json`) | `teslamate-tire-pressure` |
| | Mapa de lugares de estacionamiento (`locations.json`) | `ZzhF-aRWz` |
| | Países y ciudades visitados (`visited.json`) | `RG_DxSmgk` |
| **Vehículo y sistema** | Evolución del kilometraje (`mileage.json`) | `NjtMTFggz` |
| | Resumen estadístico (`statistics.json`) | `1EZnXszMk` |
| | Historial de actualizaciones OTA (`updates.json`) | `IiC07mgWz` |
| | Informe fiscal neerlandés de trayectos (`reports/dutch-tax.json`) | `lBIoQIggk` |
| | Monitorización de la base de datos (`database-info.json`) | `jchmDbInfo` |

</details>

### 2. Tarifas de geocercas por franjas horarias (TOU)
- Configura ventanas de tarifa eléctrica por geocerca (incluidas ventanas nocturnas de valle como `22:00–08:00`) en **Geocercas**, respaldadas por la tabla no intrusiva `tm_geofence_tariffs` (`ON DELETE CASCADE`).
- Calcula automáticamente el coste de carga segmentado en la zona horaria local al completarse la carga (`actor.rs`), con un **preajuste Punta/Valle de 1 clic** y una acción de **Recalcular cargas pasadas** mediante `PUT /api/geofences/{id}/tariffs`.

### 3. Cero descarga parásita, streaming binario y relieve SRTM instantáneo
- **Máquina de estados anti-despertar en funciones puras (`tm-core`)**: nunca llama a `vehicle_data` (que despierta el coche) durante `TryingToSleep`, `Asleep` u `Offline` (respetando `retry_after` incluso con `StreamInactive`), y a la vez tiene en cuenta el modo centinela, la preconditionación, las puertas abiertas, las actualizaciones OTA y los temporizadores de sueño.
- **Streaming WebSocket completo y relleno de elevación instantáneo**: descodifica frames JSON del WebSocket de Tesla Streaming tanto `Text` como `Binary` (`tm-crypto-api`), recurre automáticamente a lecturas SRTM `.hgt` locales (desplazamientos `read_exact_at` de `8 bytes`, **0 bytes** residentes en el heap) si el streaming se silencia (`>60 s`), y despierta al instante el worker de relleno de terreno al cerrarse un trayecto (limpiando la caché de Grafana al completarlo).
- **Apagado elegante y continuidad tras fallos**: adopta `drives` y `charging_processes` abiertos al arrancar, vierte limpiamente los `positions` en búfer ante `SIGINT`/`SIGTERM` y cierra elegantemente los clientes WebSocket.

### 4. Exportaciones GPX/CSV, sondas de estado y Basic Auth obligatoria
- **Exportación de datos**: pistas **GPX 1.1** WGS-84 de un solo trayecto (`<ele>`, `<time>`, `<tm:speed_kmh>`, `<tm:power_kw>`, `<tm:soc>`) más **exportaciones CSV** RFC-4180 con BOM UTF-8 para Trayectos y Cargas directamente desde los botones de la barra de herramientas.
- **Operaciones y seguridad**: sondas dedicadas `/health` y `/health/ready` con verificación de BD, caché de paneles con `ETag`/`304`, gzip automático en las respuestas JSON de `/api/*` y autenticación HTTP Basic (`AUTH_USERNAME` / `AUTH_PASSWORD`, dejando las sondas de estado exentas). `AUTH_PASSWORD` es **obligatorio siempre que el servidor escucha en una dirección que no sea loopback**: la aplicación se niega a arrancar sin él (los enlaces loopback y `HTTP_UNIX_SOCKET` quedan exentos), y los archivos Docker Compose incluidos lo exigen también en el momento del despliegue.

### 5. Copia cifrada en la nube con FastCDC y fusión de historial
Todas las herramientas de copia y limpieza están en **Ajustes → Avanzado · Datos y copia en la nube**:
- **Copia incremental en la nube definida por contenido**: un fragmentador de hash rodante FastCDC (deduplicación `SHA-256` + gzip + cifrado opcional `AES-256-GCM` mediante `ENCRYPTION_KEY`) sube solo los fragmentos modificados a **Google Cloud Storage**, **Google Drive**, almacenamiento **compatible con S3** o **WebDAV**.
- **Copias locales de PostgreSQL**: instantáneas gzip `pg_dump` a demanda con verificación CRC de Gzip y poda de retención (`BACKUP_SCHEDULE_HOURS=0` desactiva las copias automáticas de forma predeterminada).
- **Fusión de historial y limpieza de huérfanos**: fusiona trayectos o sesiones de carga adyacentes partida (recalculando las curvas de energía/eficiencia), repara o elimina micro-fragmentos/vacíos y consolida registros entre distintos IDs de coche.

### 6. Estado MQTT / Home Assistant en directo y varias cuentas
- **Contrato MQTT completo y estado en la interfaz**: publica temas `teslamate/cars/{id}/...` con verificación de cambios mediante `FxHashMap`, control de suscripción `command/logging`, autodescubrimiento de Home Assistant y una **insignia de estado de conexión MQTT/HA en directo** (host/puerto del broker, marca de tiempo de la última publicación y último error) en **Ajustes** y en el pie de la barra lateral.
- **Varias cuentas y enrutamiento global/China**: gestiona varias cuentas OAuth de Tesla sin conflictos (`tm_accounts` + `private.tokens` cifrados), alterna entre **inglés** y **简体中文** (y **español**), usa teselas OpenStreetMap (`WGS-84`) sin clave de API con opción de alternar coordenadas **GCJ-02**, y muestra ilustraciones de vehículos precisas por versión (Model Y Juniper, Model Y L, Model 3 Highland, Model S/X, Cybertruck).

---

## Migración sin pérdidas en 30 segundos (reversión instantánea)

Como TeslaMate-RS comparte exactamente el esquema oficial de Ecto (`public.schema_migrations`) y el cifrado `Cloak.Ciphers.AES.GCM` (`AES.GCM.V1`) — usando solo 14 tablas auxiliares aditivas con prefijo `tm_` (`7` en `public`: `tm_manual_charge_costs`, `tm_geofence_tariffs`, `tm_feature_prefs`, `tm_journeys`, `tm_journey_drives`, `tm_place_overrides`, `tm_weather_cache`; `7` en `private`: `tm_accounts`, `tm_car_accounts`, `tm_device_tokens`, `tm_pairing_codes`, `tm_web_push_vapid`, `tm_web_push_subs`, `tm_web_push_log`) sin alterar ninguna tabla oficial — los usuarios de TeslaMate **no** necesitan volver a iniciar sesión ni convertir la base de datos:

1. **Detén** los contenedores oficiales `teslamate` y `grafana` (deja tu servidor/contenedor PostgreSQL existente en marcha).
2. **Arranca `teslamate-rs`** con tus credenciales `DATABASE_*` y tu `ENCRYPTION_KEY` exactos existentes (por ejemplo, mediante [deploy/docker-compose.external-db.yml](deploy/docker-compose.external-db.yml), el add-on de Home Assistant en modo `external`, o el binario nativo).
3. **Abre el puerto `4000`**: los trayectos, cargas, geocercas e tokens OAuth de Tesla históricos se cargan de inmediato y el registro continúa sin interrupciones.
4. **Revoca cuando quieras**: detén `teslamate-rs` y vuelve a arrancar TeslaMate oficial — nunca se escriben tablas de migración incompatibles (`_sqlx_migrations`) ni cambios de esquema.

---

## Opciones de despliegue

Se requiere PostgreSQL **15–19** con las extensiones `contrib` **`cube`** y **`earthdistance`**. Elige la opción que encaje con tu entorno:

### Opción A: Instalador Docker y VPS en una línea (`Linux` / `VPS` / `NAS`)
```bash
# Instalación local/LAN rápida (detecta la zona horaria, genera secretos aleatorios y arranca un stack PG17 de bajo consumo):
curl -fsSL https://raw.githubusercontent.com/elvin-li/teslamate-rs/main/scripts/install.sh | sh

# VPS en la nube en blanco (instala Docker Engine, Caddy con HTTPS automático para tu dominio, Basic Auth y Watchtower):
curl -fsSL https://raw.githubusercontent.com/elvin-li/teslamate-rs/main/scripts/install.sh | sh -s -- \
  --install-docker --dir /opt/teslamate-rs --domain teslamate.example.com --email tu@ejemplo.com --with-watchtower

# Cloudflare Tunnel sin puertos abiertos (o añade --quick-tunnel para una preview instantánea sin dominio):
curl -fsSL https://raw.githubusercontent.com/elvin-li/teslamate-rs/main/scripts/install.sh | sh -s -- \
  --install-docker --cf-token "TU_CLOUDFLARE_TUNNEL_TOKEN"

# Actualiza una instalación existente en el sitio (conserva .env, overlays y volúmenes):
curl -fsSL https://raw.githubusercontent.com/elvin-li/teslamate-rs/main/scripts/install.sh | sh -s -- --upgrade
```
También admite `--dir <ruta>` (predeterminado `./teslamate-rs`; pasa `--dir .` si ejecutas dentro de un repo clonado), `--port <puerto>`, `--version <tag>` (`0.8.1` o `v0.8.1`), `--tz <zona>`, `--bind <dirección>`, `--with-mqtt`, `--external-db` (`--db-host`), `--email <correo>`, `--with-auth`, `--auth-user <usuario>`, `--auth-password <contraseña>`, `--no-auth`, `--status`, `--logs`, `--uninstall` (`--purge`) y `--no-start` (nota: los contenedores de túnel `cloudflare/cloudflared` requieren `amd64`/`arm64`).

> ¿Vas a lanzar una VM nueva en Hetzner, DigitalOcean, Vultr, Lightsail u Oracle Cloud? Consulta la **[guía de despliegue en la nube y VPS](docs/CLOUD_DEPLOY.md)** y la plantilla sin intervención [deploy/cloud-init.yaml](deploy/cloud-init.yaml).

### Opción B: Add-on de Home Assistant (PG17 `embedded` de bajo consumo o BD `external`)
1. Haz clic en la insignia **Add Repository** de arriba o añade `https://github.com/elvin-li/teslamate-rs` en **Ajustes → Complementos → Tienda de complementos → Repositorios**.
2. Instala **TeslaMate-RS** y elige tu modo:
   - **`database_mode: embedded`** *(predeterminado)*: ejecuta un daemon PostgreSQL 17 aislado y ultraligero (`shared_buffers=32MB`, `max_connections=20`, `jit=off`) dentro de `/data/pgdata` (incluido en las copias de HA) y genera automáticamente `/data/.encryption_key` y `/data/.pg_pass` si los dejas en blanco.
   - **`database_mode: external`**: omite el PostgreSQL embebido (**0 MB** extra de RAM de BD) y se conecta directamente a `core-postgres`, un NAS o tu servidor PostgreSQL 15–19 de TeslaMate existente con tu `ENCRYPTION_KEY` original.

Consulta [teslamate-rs/DOCS.md](teslamate-rs/DOCS.md) para todas las opciones del add-on.

### Opción C: Docker Compose (multi-arquitectura `amd64` / `arm64` / `armv7`)
```bash
cp .env.example .env
# Edita ENCRYPTION_KEY, POSTGRES_PASSWORD / DATABASE_PASS y TZ (UTC por defecto)
docker compose up -d

# Broker MQTT Mosquitto integrado opcional (configura primero DISABLE_MQTT=false en .env; enlaza 127.0.0.1:1883 por defecto):
docker compose --profile mqtt up -d
```
- El [docker-compose.yml](docker-compose.yml) predeterminado despliega un `postgres:17-alpine` ajustado (`mem_limit: 192m`, `shared_buffers=32MB`, `jit=off`) + `ghcr.io/elvin-li/teslamate-rs:latest` (`mem_limit: 64m`, `read_only: true`, con `./backups`, `./import` y `./srtm` montados y comprobación `/health/ready` integrada).
- Overlays de nube composables en `deploy/`: [HTTPS automático con Caddy](deploy/docker-compose.caddy.yml) ([`Caddyfile.example`](deploy/Caddyfile.example)), [Cloudflare Tunnel](deploy/docker-compose.cf-tunnel.yml), [Cloudflare Quick Tunnel](deploy/docker-compose.quick-tunnel.yml) y [actualización automática de la app con Watchtower](deploy/docker-compose.watchtower.yml) (configura `HTTP_BIND_ADDR=127.0.0.1` en `.env`; nota: las imágenes `cloudflare/cloudflared` requieren `amd64`/`arm64`).
- ¿Te conectas a un servidor PostgreSQL existente o a la BD de TeslaMate oficial? Ejecuta:
  ```bash
  docker compose --env-file .env -f deploy/docker-compose.external-db.yml up -d
  ```

### Opción D: Binarios precompilados (`Linux` / `macOS` / `Windows`) y script de configuración de PostgreSQL
Instala o actualiza el binario nativo verificado en **Linux (`amd64` / `arm64` / `armv7`)** o **macOS (`arm64` Apple Silicon / `amd64` Intel)** (SHA-256 comprobado contra [GitHub Releases](https://github.com/elvin-li/teslamate-rs/releases/latest); también hay un `.exe` autónomo para Windows adjunto en Releases):
```bash
# Linux (con unidad systemd y /etc/teslamate/teslamate.env):
curl -fsSL https://raw.githubusercontent.com/elvin-li/teslamate-rs/main/scripts/install-binary.sh | sh -s -- --with-systemd

# macOS Apple Silicon (/opt/homebrew/bin) — para Mac con Intel, usa --bin-dir /usr/local/bin:
curl -fsSL https://raw.githubusercontent.com/elvin-li/teslamate-rs/main/scripts/install-binary.sh | sh -s -- --bin-dir /opt/homebrew/bin
```

| Canal de distribución | Objetivo / Arquitectura | Formato | Notas |
| --- | --- | --- | --- |
| **Paquete Docker GHCR** | `linux/amd64`, `linux/arm64`, `linux/arm/v7` | Contenedor OCI multi-arquitectura | Funciona en Linux, macOS (Docker Desktop / OrbStack), Windows WSL2; el overlay `cloudflare/cloudflared` requiere `amd64`/`arm64`; add-on de HA (`amd64`, `aarch64`) |
| **Nativo Linux (musl estático)** | `linux-amd64`, `linux-arm64`, `linux-armv7` | Binario autónomo + `.sha256` | Cero dependencias de libc (VPS, NAS, Raspberry Pi 2/3/4/5/Zero 2 W; `armv7` añadido en `v0.8.1+`) |
| **Nativo macOS** | `darwin-arm64`, `darwin-amd64` | Binario autónomo + `.sha256` | Apple Silicon e Intel (`v0.8.1+`; elimina el cuarentena con `xattr -d com.apple.quarantine teslamate-rs-*` si lo descargaste del navegador) |
| **Nativo Windows** | `windows-amd64.exe` | `.exe` autónomo + `.sha256` | Windows de 64 bits (`v0.8.1+`; conéctate a PostgreSQL 15–19 nativo o Docker) |

¿Necesitas una instancia de PostgreSQL ajustada en Linux, Raspberry Pi, Armbian o macOS? Usa el script de configuración automático:
```bash
chmod +x scripts/setup-postgres.sh
./scripts/setup-postgres.sh

# Configuración mínima no interactiva para Raspberry Pi / Armbian:
./scripts/setup-postgres.sh --profile ultra-lean --non-interactive

# Host PostgreSQL existente/compartido (p. ej. junto a Immich/Nextcloud: crea rol/BD sin ajuste global):
./scripts/setup-postgres.sh --skip-install --no-tune --non-interactive

# Opcional: quita SUPERUSER tras completar la migración Ecto inicial (>= 109 migraciones):
./scripts/setup-postgres.sh --revoke-superuser --user teslamate --db teslamate
```
Plantillas de configuración y SQL autónomas: [deploy/postgres-lowmem.conf](deploy/postgres-lowmem.conf), [deploy/init-teslamate-db.sql](deploy/init-teslamate-db.sql) y [.env.example](.env.example).

#### PostgreSQL 18 / 19 autónomo (dedicado o compartido)
El Docker Compose incluido y el add-on de Home Assistant usan **`PostgreSQL 17`** por defecto para portabilidad sin configuración (y para coincidir con el `pg_dump 17` incluido en el contenedor). Al desplegar por **separado / de forma nativa** en bare metal, un VPS, macOS o un NAS, **PostgreSQL 18 o 19** funciona a la perfección sin la sobrecarga del overlay del contenedor, con la caché de páginas del SO compartida, sockets de dominio Unix opcionales (`DATABASE_SOCKET_DIR`), un `pg_dump 19` a juego y las modernas mejoras de E/S y vacuum de PG 18/19:

- **macOS (Homebrew)**: instala e inicializa PG 19 limpiamente con un solo comando (`--skip-install` también autodetecta un PG `19 / 18 / 17` instalado):
  ```bash
  ./scripts/setup-postgres.sh --pg-version 19
  ```
- **Debian / Ubuntu (repo PGDG)**: instala `postgresql-19 postgresql-contrib-19` desde el repo APT oficial de PostgreSQL (`apt.postgresql.org`) y luego inicializa la BD y el `.env` (añade `--no-tune` cuando **compartas** un servidor PG 19 con Immich, Nextcloud u otras apps):
  ```bash
  ./scripts/setup-postgres.sh --skip-install --no-tune --non-interactive
  ```
- **Docker apuntando a un PG 19 externo**: ejecuta `scripts/install.sh --external-db --db-host <host>` contra un PG 19 del host o un contenedor externo `postgres:19-alpine`.

> **Notas sobre PG 18/19**: (1) Nunca apuntes un binario nuevo de PG 19 a un directorio de datos PG 17 existente — migra versiones mayores con `pg_dump` / restauración o `pg_upgrade`. (2) Cuando el `teslamate-rs` de Docker (que incluye `pg_dump 17`) se conecta a un servidor externo PG 18/19, haz copias con el `pg_dump 18/19` del host o ejecuta el binario nativo con `PG_DUMP_BIN`.

#### Referencia de scripts de ayuda

| Script | Propósito |
| --- | --- |
| [`scripts/install.sh`](scripts/install.sh) | Instalador Docker y VPS en una línea (`--dir`, `--install-docker`, `--domain`, `--email`, `--cf-token`, `--quick-tunnel`, `--with-watchtower`, `--upgrade`, `--external-db`, `--db-host`, `--with-mqtt`, `--with-auth`, `--auth-user`, `--auth-password`, `--no-auth`, `--no-start`, `--status`, `--logs`, `--uninstall`) |
| [`scripts/install-binary.sh`](scripts/install-binary.sh) | Descarga el binario precompilado verificado para **Linux y macOS** (`amd64`/`arm64`/`armv7`) + configuración opcional de `systemd` y reinicio |
| [`scripts/setup-postgres.sh`](scripts/setup-postgres.sh) | Instala PostgreSQL 15–19 + `contrib`, ajusta hosts de baja RAM (`--no-tune` para BD compartidas), crea la BD y el `.env`, `--revoke-superuser` |
| [`scripts/backup.sh`](scripts/backup.sh) | Copia en caliente portable (`pg_dump` + verificación `gzip -t` + poda de retención `--keep` para Docker o PG nativo) |
| [`scripts/doctor.sh`](scripts/doctor.sh) | Comprobador de diagnóstico de solo lectura (`.env`, `/health/ready`, `/api/bootstrap`, MQTT, extensiones y migraciones de PG, versión de `pg_dump`, directorios escribibles) |
| [`scripts/audit-outbound.py`](scripts/audit-outbound.py) | Verificador de lista blanca de CI que escanea cada literal de URL en `crates/` y `web/` más la ausencia de `<script>` en línea |
| [`scripts/generate-sbom.py`](scripts/generate-sbom.py) | Genera un SBOM CycloneDX 1.5 JSON desde `Cargo.lock` y `web/package-lock.json` (solo stdlib de Python) |
| [`scripts/sync_upstream_check.sh`](scripts/sync_upstream_check.sh) | Compara migraciones, umbrales y paneles con el upstream [teslamate-org/teslamate](https://github.com/teslamate-org/teslamate) |

### Opción E: Compilar desde el código fuente (`launchd` en macOS / `systemd` en Linux)
```bash
cd web && npm ci && npm run build && cd ..
cargo build --release --bin teslamate-rs

# Lanzador en segundo plano para macOS Apple Silicon (autodetecta PG de Homebrew 19/18/17):
./deploy/run-macos.sh
```
Las plantillas de servicio están incluidas en [deploy/com.teslamate.rs.plist](deploy/com.teslamate.rs.plist) (macOS) y [deploy/teslamate-rs.service](deploy/teslamate-rs.service) (`systemd` de Linux con `MemoryMax=64M`).

---

## Principales endpoints de la API HTTP

| Método y ruta | Propósito |
| --- | --- |
| `GET /health` · `GET /health/ready` | Sondas de vitalidad y de preparación con verificación de BD (siempre exentas de Basic Auth) |
| `GET /api/bootstrap` · `GET /ws/live` | Estado inicial de la interfaz (`settings`, `cars`, `geofences`, `mqtt_status`, cuentas) + stream WebSocket en directo |
| `GET /api/grafana/dashboards` (`/{uid}`) | Catálogo y definiciones de paneles con caché `ETag` / `304 Not Modified` monotónica |
| `GET/PUT /api/geofences/{id}/tariffs` | Gestiona las ventanas de tarifa TOU y recalcula los costes históricos de cargas por geocerca |
| `GET /api/drives/{id}/gpx` | Exporta un trayecto individual como GPX 1.1 WGS-84 (`<ele>`, `<time>` UTC, `<tm:speed_kmh>`/`<tm:power_kw>`/`<tm:soc>`) |
| `GET /api/drives/export.csv` · `/api/charges/export.csv` | Exporta trayectos o cargas filtrados como CSV RFC-4180 con BOM UTF-8 |

---

## Variables de entorno

Todas las variables de entorno se analizan en [`crates/tm-bin/src/config.rs`](crates/tm-bin/src/config.rs) y conservan la nomenclatura oficial de TeslaMate:

| Categoría | Variable | Predeterminado | Descripción |
| --- | --- | --- | --- |
| **Base de datos** | `DATABASE_URL` | *sin definir* | URL completa de Postgres (anula `DATABASE_USER`/`PASS`/`HOST`/`PORT`/`NAME`) |
| | `DATABASE_USER` | `postgres` | Nombre del rol de PostgreSQL |
| | `DATABASE_PASS` | `postgres` | Contraseña de PostgreSQL |
| | `DATABASE_HOST` | `localhost` | Host de PostgreSQL |
| | `DATABASE_PORT` | `5432` | Puerto de PostgreSQL |
| | `DATABASE_NAME` | `teslamate` | Nombre de la base de datos PostgreSQL |
| | `DATABASE_SOCKET_DIR` | *sin definir* | Directorio de socket de dominio Unix (opcional) |
| | `DATABASE_POOL_SIZE` | `6` | Conexiones máximas del pool (Docker Compose / `.env.example` lo anulan a `3`; el pool en reposo escala hasta `0`) |
| | `DATABASE_TIMEOUT` | `60000` | Timeout de consulta en milisegundos |
| | `DATABASE_SSL` | `false` | Modo TLS (`false`, `noverify` o `true`, que requiere `DATABASE_SSL_CA_CERT_FILE`) |
| | `DATABASE_SSL_CA_CERT_FILE` | *sin definir* | Ruta a un certificado CA personalizado (obligatorio con `DATABASE_SSL=true`) |
| **Criptografía y HTTP** | `ENCRYPTION_KEY` | *sin definir* | Clave para los tokens `AES.GCM.V1` y las copias cifradas en la nube (debe coincidir con la BD oficial al migrar) |
| | `PORT` | `4000` | Puerto de escucha HTTP/WebSocket |
| | `HTTP_BINDING_ADDRESS` | `0.0.0.0` | Dirección de enlace del servidor HTTP |
| | `HTTP_UNIX_SOCKET` | *sin definir* | Ruta opcional de socket Unix para proxies inversos locales |
| | `TRUST_PROXY_HEADERS` | `false` | Confiar en las cabeceras `X-Forwarded-*` / `X-Real-IP` añadidas por el proxy (se activa automáticamente para CSRF con `HTTP_UNIX_SOCKET`, y está activado por defecto en el add-on de Home Assistant) |
| | `AUTH_USERNAME` | `admin` | Usuario de Basic Auth HTTP (activo cuando `AUTH_PASSWORD` no está vacío) |
| | `AUTH_PASSWORD` | *sin definir* | Contraseña de Basic Auth HTTP — **obligatoria para enlaces no loopback** (`/health` y `/health/ready` siguen exentos); solo puede ir vacía con `HTTP_BIND_ADDR=127.0.0.1` o `HTTP_UNIX_SOCKET` |
| | `TZ` | `UTC` | Zona horaria en tiempo de ejecución (p. ej. `UTC`, `America/New_York`, `Europe/Berlin`, `Asia/Shanghai`) |
| **Telemetría y datos** | `IMPORT_DIR` | *sin definir* | Directorio de importación TeslaFi / CSV |
| | `SRTM_CACHE_DIR` | *sin definir* | Directorio local de caché de elevación `.hgt` |
| | `DEFAULT_GEOFENCE` | *sin definir* | Etiqueta de ubicación alternativa fuera de las geocercas |
| | `DISABLE_TERRAIN` | `false` | Desactiva las búsquedas de elevación del terreno SRTM |
| | `DISABLE_TESLA_API` | `false` | Modo de solo lectura/análisis (desactiva el polling/streaming de la API de Tesla) |
| | `TESLA_WSS_USE_VIN` | `false` | Fuerza el VIN en el handshake del WebSocket de Tesla Streaming |
| | `GRAFANA_DASHBOARDS_DIR` | *sin definir* | Directorio externo para paneles JSON de Grafana adicionales/sustitutos |
| **MQTT y HA** | `DISABLE_MQTT` | `false` | Desactiva el publicador MQTT y el suscriptor de comandos |
| | `MQTT_HOST` | `localhost` | Nombre de host del broker MQTT |
| | `MQTT_PORT` | `1883` | Puerto del broker MQTT |
| | `MQTT_USERNAME` / `MQTT_PASSWORD` | *sin definir* | Credenciales del broker MQTT |
| | `MQTT_NAMESPACE` | *sin definir* | Prefijo opcional de tema MQTT |
| | `MQTT_TLS` | `false` | Activa TLS para MQTT (`rustls`) |
| | `MQTT_TLS_ACCEPT_INVALID_CERTS` | `false` | Permite certificados autofirmados en el TLS de MQTT |
| | `MQTT_HOME_ASSISTANT_DISCOVERY` | `false` | Publica entidades de autodescubrimiento MQTT de Home Assistant |
| | `MQTT_HOME_ASSISTANT_DISCOVERY_PREFIX` | `homeassistant` | Prefijo de tema del autodescubrimiento de HA |
| **Copias** | `BACKUP_DIR` | *sin definir* | Directorio para copias locales `.sql.gz` y staging de la sincronización en la nube |
| | `BACKUP_SCHEDULE_HOURS` | `0` | Intervalo de copia local automática en horas (`0` desactiva la programación automática) |
| | `BACKUP_RETENTION_COUNT` | `14` | Máximo de instantáneas locales de copia a conservar (`0` conserva todas) |
| | `PG_DUMP_BIN` | *sin definir* | Ruta personalizada al ejecutable `pg_dump` |

---

## FAQ

- **¿TeslaMate-RS despierta mi Tesla dormido?**
  No. `tm-core` aplica invariantes anti-descarga parásita estrictas: durante `TryingToSleep`, `Asleep` y `Offline` solo consulta metadatos resumidos del vehículo que no despiertan, desconecta el streaming al dormirse/el coche offline y respeta los plazos de `retry_after`.
- **¿La migración desde TeslaMate oficial es reversible?**
  Sí. Detén el contenedor oficial, arranca TeslaMate-RS contra la misma base de datos y el mismo `ENCRYPTION_KEY`, y comprueba que todo funciona. Si vuelves atrás, TeslaMate oficial lee las tablas `public.*` intactas (las tablas auxiliares `tm_*` no interfieren).
- **¿Cómo obtengo un token de refresco OAuth de Tesla de forma segura?**
  Genera tu par de tokens de acceso/refresco localmente con una herramienta de código abierto sin conexión como [Tesla Auth](https://github.com/adriankumpf/tesla_auth) y pégalo en **Ajustes → Cuenta de Tesla e importación**. No introduzcas nunca tus credenciales de Tesla en sitios web poco fiables.
- **¿Funciona con cuentas de Tesla globales y de China?**
  Sí. Los JWT de cuenta se inspeccionan automáticamente para enrutarse entre los endpoints globales (`owner-api.teslamotors.com`) y de China (`owner-api.vn.cloud.tesla.cn`), y varias cuentas pueden ejecutarse a la vez.
- **¿Los mapas requieren una clave de API?**
  No. Los mapas Leaflet 1.9 integrados funcionan directamente con teselas estándar de OpenStreetMap `WGS-84`, con una opción de alternar coordenadas `GCJ-02` disponible en Ajustes.
- **¿Por qué la elevación fue plana o faltó en un trayecto?**
  TeslaMate-RS descodifica frames de streaming tanto `Text` como `Binary` y recurre a teselas SRTM `.hgt` locales (`SRTM_CACHE_DIR=/srtm`). Asegúrate de que `./srtm:/srtm` está montado en Docker Compose (ahora incluido por defecto).
- **¿Por qué la interfaz muestra una insignia amarilla "MQTT Desconectado"?**
  Si no ejecutas un broker MQTT, configura `DISABLE_MQTT=true` en `.env` y reinicia (`install.sh` lo activa automáticamente salvo que pases `--with-mqtt`).
- **¿Puedo compartir PostgreSQL 15–19 con otras apps o quitar `SUPERUSER`?**
  Sí: pasa `--no-tune` a `setup-postgres.sh` en hosts de BD compartidos y ejecuta `./scripts/setup-postgres.sh --revoke-superuser` tras el primer arranque (`109` migraciones). Nota: si Docker (`pg_dump` v17) se conecta a un PG 18/19 externo, ejecuta `pg_dump` en el host de la BD o usa un binario nativo con `PG_DUMP_BIN`.

> Lee la **[guía completa de FAQ, proxy inverso (Nginx/Caddy/Traefik), copias/restauración y solución de problemas](docs/FAQ.md)** ([简体中文](docs/FAQ.zh-CN.md)).

---

## Seguridad y verificación de confianza cero

**No confíes, verifica.** TeslaMate-RS no contiene telemetría, analítica, servidores operados por el autor ni scripts de CDN externos. Cada respuesta lleva una Content-Security-Policy estricta `script-src 'self'` / `connect-src 'self'` (sin scripts en línea, sin `eval`), la CI aplica una lista blanca automatizada de URLs salientes y `cargo audit`, y las builds oficiales llevan atestaciones GitHub de **procedencia de build SLSA**.

```bash
# 1. Verifica que la imagen del contenedor se compiló directamente desde este repo en los Runners de GitHub
gh attestation verify oci://ghcr.io/elvin-li/teslamate-rs:latest --owner elvin-li

# 2. Audita cada literal de URL saliente y verifica cero scripts en línea localmente
python3 scripts/audit-outbound.py

# 3. Prueba primero el modo de solo lectura sin necesidad de ningún token OAuth de Tesla
DISABLE_TESLA_API=true
```

Consulta **[SECURITY.md](SECURITY.md)** para el inventario completo de dominios salientes, la verificación del SBOM CycloneDX 1.5, la arquitectura de credenciales/endurecimiento (`AES.GCM.V1`, tokens con ámbito `SHA-256`, MCP/Web Push desactivados por defecto, `read_only: true` + `cap_drop: ALL`) y la notificación privada de vulnerabilidades.

---

## Arquitectura y principio de funcionamiento

### 1. Arquitectura en tiempo de ejecución y flujo de datos de lectura/escritura rápida

<img src="docs/architecture.svg" alt="Descripción general de la arquitectura de TeslaMate-RS" width="100%" />

### 2. Topologías de despliegue de la base de datos (PG 17 integrada vs. PG 19 autónoma/compartida)

```mermaid
flowchart TB
  subgraph M1["Modo 1: Todo en uno (Docker / add-on de HA)"]
    A1["contenedor teslamate-rs<br/>mem_limit: 64m · read_only: true"] -->|"red bridge de Docker"| D1["PostgreSQL 17-alpine integrado<br/>32 MB de búferes · jit=off · pg_dump 17"]
  end

  subgraph M2["Modo 2: PG 18 / 19 autónomo (máxima velocidad)"]
    A2["binario nativo teslamate-rs<br/>systemd / launchd (~4,1-11 MB de RAM)"] -->|"TCP local o socket Unix<br/>Sin overlay de contenedor"| D2["PostgreSQL 18 / 19 dedicado en el host<br/>Ganancias de E/S y almacenamiento de PG 19 · pg_dump 19 a juego"]
  end

  subgraph M3["Modo 3: PG 19 único compartido (multi-app)"]
    A3["teslamate-rs<br/>(--no-tune + --revoke-superuser)"] --> D3["Instancia única de PostgreSQL 19 compartido<br/>db: teslamate · db: immich · db: app_db"]
    B3["Immich / VectorChord"] --> D3
    C3["Nextcloud / otras apps"] --> D3
  end
```

| Topología de despliegue | Versión de PostgreSQL | Ideal para | Ventaja principal | Comando de configuración / copia |
| --- | --- | --- | --- | --- |
| **Todo en uno (Docker / add-on de HA)** | PG 17 integrado | Raspberry Pi, Home Assistant, despliegue rápido en VPS | Cero configuración manual de BD; `/data/pgdata` o volumen aislado | `install.sh` o add-on de HA en modo `embedded` |
| **PG 18 / 19 autónomo en el host** | PG 18 o 19 del host | Entusiastas que quieren la máxima velocidad de E/S y mínima sobrecarga | Sin overlay de FS de Docker, soporte de socket Unix, `pg_dump 19` nativo | `setup-postgres.sh --pg-version 19` + `install-binary.sh` |
| **PG 19 compartido multi-app** | PG 19 del host compartido | Servidores domésticos que ya ejecutan Immich, Nextcloud, etc. | Un motor de BD comparte la caché de páginas del SO y ahorra RAM de contenedores | `setup-postgres.sh --skip-install --no-tune` + `--revoke-superuser` |

### 3. Crates y módulos del workspace de Rust

| Crate | Responsabilidad | Módulos principales |
| --- | --- | --- |
| [`crates/tm-db`](crates/tm-db) | Ejecutor de migraciones oficiales de Ecto (`109` archivos `.sql` en `migrations_ecto/`), pool con `min_connections=0`, batcher `UNNEST`, `close_drive`, motor y reescrituras SQL de Grafana, tarifas TOU, almacenamiento de banderas de funciones/viajes/clima/tokens y analítica columnar | `migrate.rs`, `pool.rs`, `batcher.rs`, `grafana_engine.rs`, `grafana_rewrites.rs`, `grafana_security.rs`, `tariffs.rs`, `extensions.rs`, `analytics.rs`, `maintenance.rs` |
| [`crates/tm-crypto-api`](crates/tm-crypto-api) | Cifrado/descifrado `Cloak.Ciphers.AES.GCM` (`AES.GCM.V1`), refresco de tokens OAuth multi-cuenta, API de propietario de Tesla y WebSocket de streaming (JSON Texto + Binario) | `vault.rs`, `oauth.rs`, `owner_api.rs`, `streaming.rs` |
| [`crates/tm-core`](crates/tm-core) | Máquina de estados del vehículo anti-despertar en funciones puras, conversiones de unidades, derivación del resumen de telemetría en directo | `machine.rs`, `summary.rs`, `units.rs`, `types.rs` |
| [`crates/tm-io`](crates/tm-io) | Publicador MQTT `rumqttc` con verificación de cambios `FxHashMap` + `MqttStatus` en directo, autodescubrimiento de HA, lector SRTM de elevación de 8 bytes sin heap, geocodificador OSM, emparejador de geocercas, importador CSV | `mqtt.rs`, `home_assistant.rs`, `srtm.rs`, `geocoder.rs`, `geofence.rs`, `importer.rs` |
| [`crates/tm-bin`](crates/tm-bin) | Punto de entrada Tokio acotado de 2 workers, actores supervisores de vehículos, servidor Axum REST/WS/GPX/CSV, Basic Auth y tokens de dispositivo con ámbito, MCP de solo lectura, Web Push en Rust puro (`ring 0.17`), caché meteorológica, servidor de assets Brotli-11, `pg_dump` local y copia en la nube FastCDC | `main.rs`, `actor.rs`, `web.rs`, `web_middleware.rs`, `web_storage.rs`, `mcp.rs`, `web_push.rs`, `device_auth.rs`, `weather.rs`, `assets.rs`, `grafana_store.rs`, `backup.rs`, `cloud_backup.rs`, `config.rs` |

### Seguimiento de TeslaMate upstream
Los metadatos del commit upstream de referencia se rastrean en [UPSTREAM_COMMIT](UPSTREAM_COMMIT) (`v4.6.0`, incluyendo las correcciones de PR upstream `#6126` / `#6106` / `#6100` / `#5928` / `#5742`). Usa `./scripts/sync_upstream_check.sh` y [UPSTREAM_UPGRADE_GUIDE.md](UPSTREAM_UPGRADE_GUIDE.md) para comparar las migraciones upstream, los umbrales de los vehículos, los temas MQTT y el SQL de los paneles.

---

## Solución de problemas y soporte

- Ejecuta el comprobador de salud y configuración de solo lectura cuando quieras (oculta todos los secretos):
  ```bash
  ./scripts/doctor.sh --dir ./teslamate-rs
  ```
- Consulta la **[guía completa de FAQ y solución de problemas](docs/FAQ.md)** para plantillas de proxy inverso, comandos manuales de restauración de `.sql.gz` y correcciones de errores comunes.
- ¿Vas a abrir una incidencia en [GitHub Issues](https://github.com/elvin-li/teslamate-rs/issues)? Incluye la salida de `doctor.sh` y los logs del contenedor, y **nunca** adjuntes `.env`, `ENCRYPTION_KEY` ni los tokens OAuth de Tesla.

---

## Licencia

Bajo licencia **AGPL-3.0-or-later** ([LICENSE](LICENSE)), alineada con el upstream [teslamate-org/teslamate](https://github.com/teslamate-org/teslamate).
