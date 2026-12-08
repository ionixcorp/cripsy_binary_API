//! Histórico de cotizaciones **tick a tick** por REST: `GET /v3/quotes`.
//!
//! No es un canal del socket: es el mismo REST público que consume la web
//! `iqoption.com/en/quotes` («Historical Quotes») y **no requiere login ni
//! `ssid`**. Devuelve el mismo flujo de cotizaciones que el stream en vivo
//! (`bid`, `ask`, `value`, `volume`, `phase` y el indicador de frame al
//! segundo exacto), así que sirve para medir densidad, latido y huecos
//! **hacia atrás**.
//!
//! LÍMITES VERIFICADOS CONTRA EL BRÓKER (2026-12-08, EURUSD-OTC/EURJPY-OTC/GBPJPY-OTC)
//!   · Retención: ~7 días. Una ventana que acaba hace 173,25 h responde; a
//!     partir de ~173,4 h devuelve `400 {"error":"to is too old"}`.
//!   · Tope de **3600 cotizaciones por respuesta**: una ventana mayor se
//!     recorta conservando la cola. Se pagina hacia atrás con
//!     `to = <ts más antiguo de la página> - 1`.
//!   · `to` tiene que quedar por detrás de `now - backoff`: si se pide el
//!     instante actual devuelve `422` (`'to' is greater than (current time -
//!     backoff)`). Usar [`safe_end`].
//!   · `value = (bid + ask) / 2`; `volume` vale 0 o 1 (no es tamaño);
//!     `round = true` marca los frames alineados al segundo (el latido).
//!   · Cotejo contra el stream en vivo (120 s de EURUSD-OTC): 404/404 `ts`
//!     presentes y 403/404 valores idénticos; el archivo es algo **más denso**
//!     que la cinta (3,94 vs 3,40 cotizaciones/s).
//!
//! Enfoque: retroceder `to` por debajo del `ts` más antiguo de cada página,
//! fusionar y deduplicar por `n` (número de secuencia del servidor). Se detiene
//! al alcanzar `from_ms`, al recibir una página vacía (retención del bróker),
//! al toparse con el corte de retención o al llegar a [`MAX_PAGES`].

use serde::Serialize;
use serde_json::Value;

use crate::broker::error::BrokerError;
use crate::transport::http::HttpClient;

use super::endpoints;

/// Tope real de cotizaciones por respuesta (verificado en vivo).
pub const QUOTES_PER_PAGE: usize = 3600;

/// Freno de seguridad para una ventana mal pedida.
pub const MAX_PAGES: usize = 5_000;

/// Retroceso mínimo exigido por el servidor en el borde reciente.
pub const BACKOFF_MS: i64 = 120_000;

/// Una cotización del histórico.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HistoricalQuote {
    /// Marca de tiempo del servidor, en milisegundos epoch.
    pub at_ms: i64,
    /// Número de secuencia del servidor (clave de deduplicación).
    pub sequence: u64,
    pub bid: f64,
    pub ask: f64,
    /// `(bid + ask) / 2`, tal como lo publica el bróker.
    pub price: f64,
    /// 0 o 1: **no** es tamaño ni número de contratos.
    pub volume: i64,
    /// Fase del mercado informada por el bróker (`"T"` en lo observado).
    pub phase: String,
    /// `true` en los frames alineados al segundo exacto (el latido).
    pub round: bool,
}

impl HistoricalQuote {
    /// Spread en precio absoluto.
    pub fn spread(&self) -> f64 {
        self.ask - self.bid
    }
}

/// Resultado de una descarga de ventana.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuotesWindow {
    /// Cotizaciones ordenadas de vieja a nueva, sin duplicados por `sequence`.
    pub quotes: Vec<HistoricalQuote>,
    /// Peticiones efectivamente enviadas.
    pub pages: usize,
    /// Se alcanzó `from_ms` (no se agotó la retención antes).
    pub complete: bool,
    /// Se detuvo por [`MAX_PAGES`] en vez de por datos.
    pub truncated: bool,
}

/// Instante máximo seguro para `to`: el servidor rechaza lo más reciente.
pub fn safe_end(now_ms: i64) -> i64 {
    now_ms - BACKOFF_MS
}

/// Páginas que harían falta para cubrir `from_ms..to_ms`.
pub fn estimated_pages(from_ms: i64, to_ms: i64, quotes_per_second: f64) -> usize {
    if to_ms <= from_ms || quotes_per_second <= 0.0 {
        return 0;
    }
    let segundos = (to_ms - from_ms) as f64 / 1000.0;
    let cotizaciones = (segundos * quotes_per_second).ceil().max(0.0) as usize;
    cotizaciones.div_ceil(QUOTES_PER_PAGE)
}

/// Descarga `from_ms..to_ms` con el tope real del bróker.
pub async fn download(
    http: &HttpClient,
    active_id: i64,
    from_ms: i64,
    to_ms: i64,
) -> Result<QuotesWindow, BrokerError> {
    download_with_page_size(http, active_id, from_ms, to_ms, QUOTES_PER_PAGE).await
}

/// Descarga con un tope de página explícito (pruebas y servidores reducidos).
///
/// El tamaño de página no viaja en la petición: el tope lo aplica el servidor
/// y el cliente sólo encadena `to`. Se recibe para documentar el tope con el
/// que se pagina y para que los servidores de prueba lo respeten.
pub async fn download_with_page_size(
    http: &HttpClient,
    active_id: i64,
    from_ms: i64,
    to_ms: i64,
    _page_size: usize,
) -> Result<QuotesWindow, BrokerError> {
    if to_ms <= from_ms {
        return Ok(QuotesWindow {
            quotes: Vec::new(),
            pages: 0,
            complete: true,
            truncated: false,
        });
    }
    let mut quotes: Vec<HistoricalQuote> = Vec::new();
    let mut pages = 0usize;
    let mut to = to_ms;
    let mut truncated = false;
    let mut complete = false;

    loop {
        if pages >= MAX_PAGES {
            truncated = true;
            break;
        }
        if to <= from_ms {
            complete = true;
            break;
        }
        let path = format!(
            "{}?from={from_ms}&to={to}&active_id={active_id}&only_round=false&split_normalization=true",
            endpoints::QUOTES_PATH
        );
        let cuerpo = http.get_json(&path).await?;
        pages += 1;
        let pagina = parse_page(&cuerpo);
        if pagina.is_empty() {
            // Retención del bróker: no hay nada más viejo.
            complete = true;
            break;
        }

        let antes = quotes.len();
        quotes.extend(pagina.iter().cloned().filter(|q| q.at_ms >= from_ms));
        quotes.sort_by_key(|q| (q.at_ms, q.sequence));
        quotes.dedup_by_key(|q| q.sequence);

        let Some(mas_vieja) = quotes.first().map(|q| q.at_ms) else {
            complete = true;
            break;
        };
        // Sin datos nuevos ni avance del borde: no tiene sentido seguir.
        if quotes.len() == antes && mas_vieja >= to {
            complete = true;
            break;
        }
        let siguiente = mas_vieja.saturating_sub(1);
        if siguiente >= to {
            complete = true;
            break;
        }
        to = siguiente;
    }

    Ok(QuotesWindow {
        quotes,
        pages,
        complete,
        truncated,
    })
}

/// Convierte el cuerpo `{"quotes":[…]}` en cotizaciones, tolerando huecos.
pub fn parse_page(cuerpo: &Value) -> Vec<HistoricalQuote> {
    let Some(lista) = cuerpo.get("quotes").and_then(|q| q.as_array()) else {
        return Vec::new();
    };
    lista
        .iter()
        .filter_map(|q| {
            Some(HistoricalQuote {
                at_ms: q.get("ts")?.as_i64()?,
                sequence: q.get("n")?.as_u64()?,
                bid: q.get("bid")?.as_f64()?,
                ask: q.get("ask")?.as_f64()?,
                price: q.get("value").and_then(|v| v.as_f64()).unwrap_or_else(|| {
                    let bid = q.get("bid").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let ask = q.get("ask").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    (bid + ask) / 2.0
                }),
                volume: q.get("volume").and_then(|v| v.as_i64()).unwrap_or(0),
                phase: q
                    .get("phase")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                round: q.get("round").and_then(|v| v.as_bool()).unwrap_or(false),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::config::TransportConfig;

    /// Servidor efímero que pagina un conjunto fijo de cotizaciones.
    async fn servidor(datos: Vec<Value>, por_pagina: usize) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let datos = datos.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let peticion = String::from_utf8_lossy(&buf[..n]).to_string();
                    let to: i64 = peticion
                        .split("to=")
                        .nth(1)
                        .and_then(|s| s.split('&').next())
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    let mut filtrados: Vec<Value> = datos
                        .iter()
                        .filter(|q| q["ts"].as_i64().unwrap_or(0) <= to)
                        .cloned()
                        .collect();
                    if filtrados.len() > por_pagina {
                        filtrados = filtrados.split_off(filtrados.len() - por_pagina);
                    }
                    let cuerpo = serde_json::json!({ "quotes": filtrados }).to_string();
                    let respuesta = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{cuerpo}",
                        cuerpo.len()
                    );
                    let _ = sock.write_all(respuesta.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    fn cotizacion(ts: i64) -> Value {
        serde_json::json!({
            "ts": ts, "n": ts as u64, "bid": 1.0, "ask": 1.2,
            "value": 1.1, "volume": 0, "phase": "T", "round": false
        })
    }

    #[tokio::test]
    async fn pagina_hacia_atras_y_deduplica() {
        let datos: Vec<Value> = (0..8).map(|i| cotizacion(1_000 + i * 1_000)).collect();
        let base = servidor(datos, 3).await;
        let http = HttpClient::new(&base, TransportConfig::default()).unwrap();
        let ventana = download_with_page_size(&http, 76, 0, 10_000, 3)
            .await
            .expect("la descarga debe funcionar");
        assert_eq!(ventana.quotes.len(), 8);
        assert!(ventana.pages >= 3, "páginas: {}", ventana.pages);
        assert!(ventana.complete);
        assert!(!ventana.truncated);
        // Ordenadas y sin duplicados.
        let mut ts: Vec<i64> = ventana.quotes.iter().map(|q| q.at_ms).collect();
        let original = ts.clone();
        ts.sort_unstable();
        ts.dedup();
        assert_eq!(ts, original);
    }

    #[tokio::test]
    async fn pagina_vacia_cierra_la_ventana() {
        let base = servidor(Vec::new(), 3).await;
        let http = HttpClient::new(&base, TransportConfig::default()).unwrap();
        let ventana = download_with_page_size(&http, 76, 0, 10_000, 3)
            .await
            .unwrap();
        assert!(ventana.quotes.is_empty());
        assert_eq!(ventana.pages, 1);
        assert!(ventana.complete);
    }

    #[test]
    fn parse_page_tolera_campos_ausentes() {
        let cuerpo = serde_json::json!({
            "quotes": [
                {"ts": 5, "n": 7, "bid": 1.0, "ask": 1.5, "value": 1.25,
                 "volume": 1, "phase": "T", "round": true},
                {"ts": 6}
            ]
        });
        let quotes = parse_page(&cuerpo);
        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0].spread(), 0.5);
        assert!(quotes[0].round);
    }

    #[test]
    fn safe_end_y_estimacion() {
        assert_eq!(safe_end(1_000_000), 1_000_000 - BACKOFF_MS);
        assert_eq!(estimated_pages(0, 3_600_000, 3.9), 4);
        assert_eq!(estimated_pages(0, 0, 3.9), 0);
    }
}
