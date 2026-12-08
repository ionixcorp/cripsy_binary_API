# Históricos: límites verificados

Los datos históricos se piden con `get_candles(...)`. Los límites están
**verificados en vivo** contra el bróker (2026-10-27):

| Tamaño de vela | Profundidad máxima |
|---|---|
| 1 segundo | **7 días exactos** (a 14 días: 0 velas) |
| 1 minuto | entre 45 y 90 días |
| 5 minutos | entre 270 y 330 días |
| 15 min, 1 h, 4 h, 1 día | **más de 2 años** |

Reglas prácticas:

- `count` máximo por petición: **1000 velas** (pedir más devuelve 1000).
- `to` debe ser el **inicio de una vela ya cerrada**. Usa el ayudante
  `broker::historico::ultimo_cierre(ahora, intervalo)`, que resta un paso al
  múltiplo del intervalo; con `to` dentro de la vela en curso la respuesta llega
  vacía.
- Los datos son contiguos: sin huecos dentro de la ventana disponible.

Tamaños disponibles: 1, 5, 15, 30, 60, 300, 900, 3600, 14400 y 86400 s.

## Descargar toda la semana en velas de 1 s

Iterando `end_time` hacia atrás, `count × interval` segundos por petición:

```rust
let mut fin = None;
loop {
    let velas = broker.get_candles(CandleRequest {
        symbol: "USDZAR-OTC".into(),
        interval: 1,
        count: 1000,
        end_time: fin,
    }).await?;
    if velas.is_empty() { break; }
    fin = Some(velas.last().unwrap().from);
    // ~605 peticiones cubren los 7 días completos de este activo
}
```

El protocolo también permite paginar por id (`to_id`), pero **nuestra API aún
no lo expone**: la descarga se hace iterando `end_time` hacia atrás.

## Cotizaciones tick a tick: `GET /v3/quotes`

Las **velas** no llevan densidad: `volume` viene en 0 y la vela de 1 s sólo dice
si el precio se movió en ese segundo, no cuántas veces. Las **cotizaciones** sí
existen en el pasado, por un REST público que **no es un canal del socket** y
que no requiere `ssid`: el mismo que consume la web `iqoption.com/en/quotes`.

Límites **verificados en vivo** (2026-12-08, EURUSD-OTC / EURJPY-OTC / GBPJPY-OTC):

| Aspecto | Valor |
|---|---|
| Endpoint | `GET https://api.iqoption.com/v3/quotes?from=<ms>&to=<ms>&active_id=<opcode>&only_round=false&split_normalization=true` |
| Autenticación | **ninguna** (público; no usa `ssid`) |
| Retención | **~7 días**: ventana que acaba hace 173,25 h responde; desde ~173,4 h devuelve `400 {"error":"to is too old"}` |
| Tope por respuesta | **3600 cotizaciones**; conserva la cola de la ventana |
| Borde reciente | `to` debe quedar detrás de `now - backoff`; si no, `422 'to' is greater than (current time - backoff)` |
| Campos | `ts` (ms), `n` (secuencia), `bid`, `ask`, `value = (bid + ask) / 2`, `volume` (0/1, **no** es tamaño), `phase`, `round` (frame al segundo exacto) |

Reglas prácticas:

- Paginar hacia atrás con `to = <ts más antiguo de la página> - 1`; el tope de
  3600 no limita la ventana, sólo el número de peticiones.
- Usar `broker::iq_option::rest_quotes::safe_end(ahora_ms)` como `to` reciente.
- Deduplicar por `n`: al encadenar páginas puede repetirse el borde.

```rust
use cripsy_binary_api::broker::iq_option::rest_quotes;

let ahora = std::time::SystemTime::now()   // ms epoch del reloj del sistema
    .duration_since(std::time::UNIX_EPOCH)?.as_millis() as i64;
let hasta = rest_quotes::safe_end(ahora);
let desde = hasta - 24 * 3_600_000;        // 24 h
let ventana = broker
    .download_historical_ticks("EURUSD-OTC", desde, hasta)
    .await?;
println!("{} cotizaciones en {} páginas", ventana.quotes.len(), ventana.pages);
```

Rendimiento medido: ~430 ms por página, **94 páginas** para 24 h
(336 350 cotizaciones) y **~570 páginas** para los 7 días de un activo. El
archivo REST es algo **más denso** que el stream en vivo (3,94 vs 3,40
cotizaciones/s en la misma ventana), y sus `ts` coinciden al 100 % con la cinta
del socket.

La densidad sigue existiendo **también** en vivo (ver la próxima página); lo que
cambia es que ya no hace falta grabarla para poder medirla hacia atrás.
