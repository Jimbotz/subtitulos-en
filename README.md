# Subtítulos EN → ES

Subtítulos en vivo, sobre cualquier ventana de Windows, para **todo lo que suena en tu PC en inglés**: llamadas de
Discord, partidas en línea, streams, videos, clases. Una ventana transparente, siempre encima y sin bordes escribe
lo que se dice en inglés y, debajo de cada línea, su traducción al español.

Todo corre **en tu computadora, en el CPU**: no se manda audio ni texto a ningún servidor, no hay cuentas ni
suscripción, y no le quita la tarjeta de video al juego.

![Inglés con su traducción debajo](docs/traduccion-en-es.jpg)

| Solo español | Ajustes |
|---|---|
| ![Solo la traducción](docs/solo-es.jpg) | ![Panel de ajustes](docs/ajustes.jpg) |

## Por qué existe: romper la barrera del idioma

Gran parte de internet habla en inglés: los equipos aleatorios en un juego, las comunidades de Discord, los tutoriales,
las conferencias, el streamer que sigues. Quien no lo domina se queda a medias: entiende algunas palabras, pierde el
hilo, deja de participar o ni siquiera entra. Esa barrera no es de capacidad, es de acceso.

Los subtítulos automáticos que existen viven dentro de una sola aplicación (YouTube, Teams, Meet), mandan tu audio a
la nube o piden una tarjeta de video dedicada. Este proyecto toma otro camino:

- **Funciona con cualquier fuente de audio.** Escucha la salida de audio de Windows, así que da igual si la voz viene
  de un juego, de una llamada o del navegador.
- **Es privado.** Las conversaciones se quedan en tu máquina. Nada sale a internet salvo la descarga única de los
  modelos.
- **Es ligero.** Pensado para correr *mientras juegas*: ~0.6–1 núcleo de CPU y prioridad baja, para que el juego
  siempre gane.
- **Sirve para aprender, no solo para entender.** Ves el inglés y el español juntos, línea por línea. Puedes copiar
  cualquier frase con un clic y todo queda guardado en un historial de texto para repasarlo después.

La meta no es reemplazar aprender inglés: es que nadie se quede fuera de una conversación mientras aprende.

## Descargar

Baja `subtitulos.exe` de [Releases](https://github.com/Jimbotz/subtitulos-en/releases/latest) y ponlo en una carpeta
propia: ahí mismo crea `modelos\` e `historial\`. Necesita Windows 10/11 de 64 bits, un CPU con AVX2 (casi cualquiera
de 2015 en adelante) y el [Visual C++ Redistributable](https://aka.ms/vs/17/release/vc_redist.x64.exe), que la mayoría
de las PCs ya tiene. El exe no está firmado: si Windows SmartScreen lo detiene, elige *Más información → Ejecutar de
todas formas*.

## Cómo se usa

1. Abre `subtitulos.exe`. La primera vez descarga el modelo de reconocimiento (Small, 181 MB) junto al exe.
2. Pon audio en inglés. Las líneas aparecen al terminar cada frase; en gris, la vista previa de lo que se está diciendo.
3. En **Ajustes → Traducción** enciende "Traducir al español" (descarga el traductor, 113 MB, una sola vez).

| Acción | Qué hace |
|---|---|
| Clic en una línea | La selecciona (puedes seleccionar varias) |
| Doble clic | Copia esa línea |
| Botón copiar | Copia las líneas seleccionadas, o todas |
| Botón `EN+ES` / `ES` / `EN` | Cambia qué idioma se muestra; copiar copia lo que se ve |
| Pausa, limpiar, carpeta | Pausa la escucha, limpia la pantalla, abre el historial |
| Arrastrar la barra de arriba | Mueve la ventana; las orillas la cambian de tamaño |

El historial se guarda en `historial\AAAA-MM-DD.txt` junto al exe, con la hora de cada línea y su traducción
(`[hora] ES: …`).

Ajustes disponibles: modelo (Tiny / Base / Small), vista previa encendida o apagada, sensibilidad del micrófono
virtual (súbela si el juego tiene mucha música), hilos de CPU, opacidad del fondo y tamaño de letra.

## Metodología

```
 salida de audio de Windows
        │  WASAPI loopback (cpal)
        ▼
 mezcla a mono + remuestreo a 16 kHz ──► búfer de la frase actual
        │                                   │
        │                     energía por bloques de 30 ms:
        │                     600 ms de silencio cierran la frase,
        │                     o corte en el punto más callado entre 6 y 10 s
        ▼                                   ▼
 detector de voz (Silero VAD) ── ¿hay voz? ──► Whisper (inglés, CPU)
                                                   │
                                   vista previa (gris) cada ≥1.5 s
                                   línea final al cerrar la frase
                                                   ▼
                      hilo de traducción (prioridad baja) ── Opus-MT EN→ES (ONNX int8)
                                                   ▼
                                    ventana egui transparente + historial
```

### 1. Captura

`src/audio.rs` abre el dispositivo de salida predeterminado en modo *loopback* de WASAPI: recibe exactamente lo que
suena en las bocinas o audífonos, sin cables virtuales ni drivers extra. Cada bloque se mezcla a mono y se remuestrea
a 16 kHz (lo que espera Whisper) con promedio por bloques e interpolación lineal.

### 2. Segmentación en frases

Whisper trabaja mejor con frases completas que con trozos de longitud fija. `src/asr.rs` mide la energía (RMS) en
ventanas de 30 ms:

- **600 ms de silencio** después de hablar cierran la frase.
- Si alguien habla sin parar, la frase se corta a más tardar a los **10 s**, en el punto más silencioso entre los 6 y
  los 10 s, para no partir una palabra.
- El silencio largo se descarta del búfer para no acumular audio inútil.

### 3. Detector de voz antes de Whisper

Música, disparos y ruido del juego superan el umbral de energía pero no son voz, y Whisper tiende a "inventar"
texto con ellos. Antes de transcribir, cada fragmento pasa por **Silero VAD** (0.8 MB, ~25 ms por cada 11 s de audio):
si no detecta voz, Whisper ni se ejecuta. Además se filtran las alucinaciones típicas ("Thank you.", "um", "Mm-hmm",
"you"…).

### 4. Reconocimiento con Whisper

Se usa [whisper.cpp](https://github.com/ggml-org/whisper.cpp) (vía `whisper-rs`) con los modelos **solo inglés**
cuantizados a 5 bits (`*.en-q5_1`), en modo *greedy*, sin contexto entre frases (evita que un error se arrastre) y un
solo segmento por frase.

Mientras alguien habla, se transcribe una **vista previa** del audio acumulado. Su frecuencia se adapta sola: cada
1.5 s de audio nuevo, o el doble de lo que tardó la última vista previa si el CPU va apretado.

### 5. Traducción

`src/translate.rs` traduce con **Opus-MT en→es** (Helsinki-NLP, arquitectura Marian), exportado a ONNX y
cuantizado a int8, sobre ONNX Runtime en CPU:

- Solo se traducen las **líneas finales**, nunca la vista previa: no se gasta CPU en texto que va a cambiar.
- Corre en **su propio hilo con prioridad baja**; si se atrasa, el reconocimiento no se detiene.
- Cada línea se parte en **oraciones** y se traducen una por una: Marian tiende a omitir la segunda oración cuando
  le llegan dos juntas ("I don't know what it's called. Go ahead." perdía el "Adelante").
- El modelo se carga la primera vez que se necesita y **se libera al apagar la traducción**.

## Optimización

Cada cambio se midió antes de quedarse. Medidas en un Ryzen 7 9700X (8 núcleos / 16 hilos).

| Qué | Antes | Después | Cómo |
|---|---|---|---|
| Transcribir 11 s de audio (Small) | 28.6 s | **1.0 s** | En MSVC, `cmake-rs` compilaba whisper.cpp sin `/O2`. Se fuerzan los flags de Release en `.cargo/config.toml` |
| Costo del encoder en frases cortas | ventana de 30 s fija | ~3× menos | `audio_ctx` proporcional al largo real de la frase |
| CPU en silencio o solo con música | Whisper corriendo | **~0.05 núcleos** | Silero VAD decide si vale la pena llamar a Whisper |
| Impacto en el juego | prioridad normal | prioridad baja | Todo el proceso en `BELOW_NORMAL_PRIORITY_CLASS`: ggml crea sus propios hilos, así que bajar solo uno no basta |
| RAM del traductor (arena de ONNX) | +500 MB | 0 extra | Arena y *memory pattern* de ONNX Runtime apagados: reservaban un bloque por cada largo de frase |
| RAM del tokenizador | ~50 MB | ~5 MB | Tokenizador SentencePiece Unigram propio (`src/spm.rs`) en lugar del crate `tokenizers`; verificado idéntico en 1,135 frases reales |
| Traductor cuando no se usa | cargado siempre | 0 MB | Carga perezosa y liberación al apagar la traducción |
| Interfaz | — | 74 MB | egui con OpenGL (glow), sin navegador embebido; repinta solo cuando hay eventos |

Probado y descartado, con números:

- **`flash_attn` en Whisper:** ahorra ~25 MB, pero en CPU es más lento con todos los modelos (Small 1.40 s contra 1.21 s).
- **Sin optimización de grafo en ONNX:** ahorra 31 MB, pero traduce 60 % más lento (660 contra 410 ms por frase).
- **Modelos más grandes:** Medium y Large-v3-turbo no mejoran lo suficiente para su costo en tiempo real (tabla abajo).
- **"Vaciar" la memoria a la fuerza** (`EmptyWorkingSet`) para que el Administrador de tareas muestre menos: no se
  usa. Solo cuentan las reducciones reales.

### Consumo

Con audio real en inglés, Small, vista previa encendida:

| | CPU | RAM (Administrador de tareas) |
|---|---|---|
| Sin traducción | ~0.6–1.0 núcleos (4–6 % del CPU) | ~450 MB |
| Con traducción | +0.07 núcleos | ~640 MB |
| En silencio | ~0.05 núcleos | igual |

Desglose de la RAM: interfaz 74 MB, pesos de Whisper Small 190 MB, memoria de trabajo de Whisper 160 MB, detector de
voz 6 MB, traductor 185 MB.

### Modelos de Whisper (11 s de audio, 4 hilos)

| Modelo | Tiempo | Resultado |
|---|---|---|
| Base | 0.35 s | Rápido, con errores ("asked not" en vez de "ask not") |
| **Small** (recomendado) | 1.21 s | Correcto |
| Medium | 3.80 s | Correcto |
| Large-v3-turbo | 5.78 s | Correcto |

Small da la mejor relación entre precisión y costo para usar mientras juegas. Base ahorra ~190 MB de RAM a cambio de
más errores.

### Traducción

Carga en 0.3 s; **100–550 ms por frase** (las cortas, 120–200 ms). Ejemplos reales:

| Inglés | Español |
|---|---|
| I'm not sure if it's a good idea to play this game. | No estoy seguro de si es una buena idea jugar este juego. |
| Yeah, give me five minutes, I'm finishing a match. | Sí, dame cinco minutos, estoy terminando un partido. |
| I think we should be here with them | Creo que deberíamos estar aquí con ellos. |
| And so my fellow Americans, ask not what your country can do for you… | Y, por eso, compatriotas americanos, no pregunten qué puede hacer su país por ustedes… |

## Límites conocidos

- **Jerga de juegos:** se traduce literal. "Can you push mid with me? Their jungler is top side." sale como
  "¿Puedes empujarme a la mitad? Su selva está en la parte superior."
- **Solo inglés:** los modelos `.en` convierten cualquier otro idioma en "inglés inventado". Si en la llamada se mezcla
  español, esas líneas salen sin sentido.
- **Voces encimadas o con mucha música** bajan la precisión; subir la sensibilidad ayuda.
- **`cargo build` compila para el CPU donde se construye** (`GGML_NATIVE`, por ejemplo AVX-512). El exe de Releases
  se compila para AVX2 (ver abajo) para que funcione en otras máquinas.
- Solo Windows (usa WASAPI loopback y la fuente Segoe de Windows).

## Compilar

Requisitos: Windows 10/11, [Rust](https://rustup.rs) estable, Visual Studio Build Tools (C++) y Python.

`whisper-rs` compila whisper.cpp y necesita **cmake** y **libclang**. Este repo los espera en un entorno virtual
local, `.herramientas`, ya apuntado desde `.cargo/config.toml`:

```powershell
py -m venv .herramientas
.herramientas\Scripts\pip install cmake libclang
cargo build --release
```

Para un exe que funcione en otras PCs (el de Releases), en PowerShell:

```powershell
$env:GGML_NATIVE='OFF'; $env:GGML_AVX2='ON'; $env:GGML_FMA='ON'; $env:GGML_F16C='ON'; $env:GGML_AVX512='OFF'
$env:CARGO_TARGET_DIR='target\portable'; cargo build --release
```

El ejecutable queda en `target\release\subtitulos.exe` (~32 MB; incluye ONNX Runtime, no necesita DLLs aparte). Los
modelos se descargan solos a `target\release\modelos\` la primera vez que se usan.

Pruebas y lint:

```powershell
cargo test --release
cargo clippy --release
```

### Estructura

| Archivo | Qué hace |
|---|---|
| `src/main.rs` | Ventana, interfaz, ajustes, historial, copiar |
| `src/audio.rs` | Captura WASAPI loopback y remuestreo a 16 kHz mono |
| `src/asr.rs` | Segmentación, detector de voz, Whisper y descarga de modelos |
| `src/translate.rs` | Opus-MT sobre ONNX Runtime: encoder, decodificación *greedy*, corte en oraciones |
| `src/spm.rs` | Tokenizador SentencePiece Unigram mínimo |

## Créditos

- [whisper.cpp](https://github.com/ggml-org/whisper.cpp) y los modelos Whisper de OpenAI (MIT), vía
  [whisper-rs](https://github.com/tazz4843/whisper-rs).
- [Silero VAD](https://github.com/snakers4/silero-vad) (MIT), en formato ggml de
  [ggml-org/whisper-vad](https://huggingface.co/ggml-org/whisper-vad).
- [Opus-MT en-es](https://huggingface.co/Helsinki-NLP/opus-mt-en-es) de Helsinki-NLP (CC-BY 4.0), exportado a ONNX
  por [Xenova](https://huggingface.co/Xenova/opus-mt-en-es).
- [ONNX Runtime](https://onnxruntime.ai) vía [ort](https://github.com/pykeio/ort),
  [egui/eframe](https://github.com/emilk/egui) y [cpal](https://github.com/RustAudio/cpal).

## Licencia

El código de este repositorio es [MIT](LICENSE). Los modelos que la app descarga tienen sus propias licencias
(arriba, en Créditos); Opus-MT es CC-BY 4.0 y pide dar crédito a Helsinki-NLP.
