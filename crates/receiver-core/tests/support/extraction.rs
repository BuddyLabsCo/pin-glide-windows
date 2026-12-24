use std::sync::Arc;

use receiver_core::{
    Acquisition, BuiltInInference, Core, CustomModel, ExtractionProvider, Inference,
};
use tokio::sync::{mpsc, oneshot};

pub enum Call {
    Acquire(oneshot::Sender<Result<(), ()>>),
    Infer(String, oneshot::Sender<Result<Option<String>, ()>>),
    BuiltIn {
        original: String,
        base_url: String,
        model: String,
        key: String,
        reply: oneshot::Sender<Result<Option<String>, ()>>,
    },
    Custom(
        String,
        CustomModel,
        String,
        oneshot::Sender<Result<Option<String>, ()>>,
    ),
}

impl Call {
    pub fn expect_built_in(
        self,
        body: &str,
        configuration: (&str, &str, &str),
    ) -> oneshot::Sender<Result<Option<String>, ()>> {
        let Self::BuiltIn {
            original,
            base_url,
            model,
            key,
            reply,
        } = self
        else {
            panic!("expected inference with acquired Built-in credentials");
        };
        assert_eq!(original, body);
        assert_eq!(
            (base_url.as_str(), model.as_str(), key.as_str()),
            configuration
        );
        reply
    }
}
struct Provider(mpsc::UnboundedSender<Call>);

pub fn control(core: &Core) -> mpsc::UnboundedReceiver<Call> {
    let (calls, read) = mpsc::unbounded_channel();
    core.set_test_extraction_provider(Arc::new(Provider(calls)));
    read
}

impl ExtractionProvider for Provider {
    fn acquire(&self) -> Acquisition<'_> {
        Box::pin(async move {
            let (reply, wait) = oneshot::channel();
            self.0.send(Call::Acquire(reply)).map_err(|_| ())?;
            wait.await.map_err(|_| ())??;
            let inference: BuiltInInference<'_> = Box::new(move |original| {
                Box::pin(async move {
                    let (reply, wait) = oneshot::channel();
                    self.0
                        .send(Call::Infer(original.into(), reply))
                        .map_err(|_| ())?;
                    wait.await.map_err(|_| ())?
                })
            });
            Ok(inference)
        })
    }

    fn infer_built_in<'a>(
        &'a self,
        base_url: &'a str,
        model: &'a str,
        key: &'a str,
        original: &'a str,
    ) -> Inference<'a> {
        Box::pin(async move {
            let (reply, wait) = oneshot::channel();
            self.0
                .send(Call::BuiltIn {
                    original: original.into(),
                    base_url: base_url.into(),
                    model: model.into(),
                    key: key.into(),
                    reply,
                })
                .map_err(|_| ())?;
            wait.await.map_err(|_| ())?
        })
    }

    fn infer_custom<'a>(
        &'a self,
        model: &'a CustomModel,
        api_key: &'a str,
        original: &'a str,
    ) -> Inference<'a> {
        Box::pin(async move {
            let (reply, wait) = oneshot::channel();
            self.0
                .send(Call::Custom(
                    original.into(),
                    model.clone(),
                    api_key.into(),
                    reply,
                ))
                .map_err(|_| ())?;
            wait.await.map_err(|_| ())?
        })
    }
}
