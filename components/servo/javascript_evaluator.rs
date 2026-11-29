/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::atomic::{AtomicUsize, Ordering};

use embedder_traits::{JSValue, JavaScriptEvaluationError, JavaScriptEvaluationId};
use rustc_hash::FxHashMap;
use servo_base::id::WebViewId;
use servo_constellation_traits::EmbedderToConstellationMessage;

use crate::proxies::ConstellationProxy;

struct PendingEvaluation {
    callback: Box<dyn FnOnce(Result<JSValue, JavaScriptEvaluationError>)>,
}

/// Partii: fire-and-forget evaluations ([`JavaScriptSender`]) take their ids from the top half of the id space, so
/// they never meet the evaluator's own counter (which starts at 0), and their results are dropped on arrival.
const DETACHED_ID_BASE: usize = 1 << (usize::BITS - 1);
static NEXT_DETACHED_ID: AtomicUsize = AtomicUsize::new(DETACHED_ID_BASE);

/// Partii: a `Send + Clone` handle that evaluates scripts in one webview from any thread, without a result: the
/// script goes straight to the constellation, skipping the embedder's main thread (partii-tauri-runtime: Tauri's
/// event and IPC-reply scripts, whose results nobody reads; a 300 B record spent ~0.3 ms before its script started,
/// most of it in the hop to the main thread). Same channel as [`crate::WebView::evaluate_javascript`], so scripts
/// sent from one thread keep their order; a script and an `evaluate_javascript` from different threads are ordered
/// by when they were sent.
#[derive(Clone)]
pub struct JavaScriptSender {
    webview_id: WebViewId,
    constellation_proxy: ConstellationProxy,
}

impl JavaScriptSender {
    pub(crate) fn new(webview_id: WebViewId, constellation_proxy: ConstellationProxy) -> Self {
        Self {
            webview_id,
            constellation_proxy,
        }
    }

    /// The webview this handle evaluates in.
    pub fn webview_id(&self) -> WebViewId {
        self.webview_id
    }

    /// Evaluates `script` in the webview's top-level page; the result (or error) is dropped.
    pub fn evaluate(&self, script: String) {
        let evaluation_id = JavaScriptEvaluationId(NEXT_DETACHED_ID.fetch_add(1, Ordering::Relaxed));
        self.constellation_proxy
            .send(EmbedderToConstellationMessage::EvaluateJavaScript(
                self.webview_id,
                evaluation_id,
                script,
            ));
    }
}

pub(crate) struct JavaScriptEvaluator {
    current_id: JavaScriptEvaluationId,
    constellation_proxy: ConstellationProxy,
    pending_evaluations: FxHashMap<JavaScriptEvaluationId, PendingEvaluation>,
}

impl JavaScriptEvaluator {
    pub(crate) fn new(constellation_proxy: ConstellationProxy) -> Self {
        Self {
            current_id: JavaScriptEvaluationId(0),
            constellation_proxy,
            pending_evaluations: Default::default(),
        }
    }

    fn generate_id(&mut self) -> JavaScriptEvaluationId {
        let next_id = JavaScriptEvaluationId(self.current_id.0 + 1);
        std::mem::replace(&mut self.current_id, next_id)
    }

    pub(crate) fn evaluate(
        &mut self,
        webview_id: WebViewId,
        script: String,
        callback: Box<dyn FnOnce(Result<JSValue, JavaScriptEvaluationError>)>,
    ) {
        let evaluation_id = self.generate_id();
        self.constellation_proxy
            .send(EmbedderToConstellationMessage::EvaluateJavaScript(
                webview_id,
                evaluation_id,
                script,
            ));
        self.pending_evaluations
            .insert(evaluation_id, PendingEvaluation { callback });
    }

    pub(crate) fn finish_evaluation(
        &mut self,
        evaluation_id: JavaScriptEvaluationId,
        result: Result<JSValue, JavaScriptEvaluationError>,
    ) {
        if evaluation_id.0 >= DETACHED_ID_BASE {
            // A JavaScriptSender evaluation: nobody waits for it.
            if let Err(error) = result {
                log::debug!("Detached JavaScript evaluation failed: {error:?}");
            }
            return;
        }
        (self
            .pending_evaluations
            .remove(&evaluation_id)
            .expect("Received request to finish unknown JavaScript evaluation.")
            .callback)(result)
    }
}
