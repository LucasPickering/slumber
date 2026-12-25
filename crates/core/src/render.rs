//! Template rendering tools. This is a wrapper around the template engine from
//! [slumber_template], with context and functions specific to rendering HTTP
//! requests.

mod functions;
#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "test"))]
use crate::collection::Recipe;
use crate::{
    collection::{Collection, Profile, ProfileId, RecipeId, Template},
    http::{
        Exchange, RequestSeed, ResponseRecord, StoredRequestError,
        TriggeredRequestError,
    },
    render::functions::RequestTrigger,
};
use async_trait::async_trait;
use bytes::Bytes;
use chrono::Utc;
use derive_more::derive::Display;
use indexmap::IndexMap;
use itertools::Itertools;
use petitscript::{
    Environment, ModuleBuilder, Program, Value, World,
    error::{RuntimeError, RuntimeErrorKind},
    serde::{from_value, to_value},
    value::Object,
};
use serde::Deserialize;
use std::{
    fmt::Debug, io, iter, path::PathBuf, process::ExitStatus, rc::Rc, sync::Arc,
};
use thiserror::Error;

impl Template {
    /// TODO
    pub async fn render_json(
        &self,
        context: &Rc<TemplateContext>,
    ) -> Result<serde_json::Value, RuntimeError> {
        self.render_value(context).await
    }

    /// TODO
    pub async fn render_string(
        &self,
        context: &Rc<TemplateContext>,
    ) -> Result<String, RuntimeError> {
        self.render_value(context)
            .await
            .map(|value| value.to_string().into())
    }

    /// TODO
    pub async fn render_bytes(
        &self,
        context: &Rc<TemplateContext>,
    ) -> Result<Bytes, RuntimeError> {
        todo!()
    }

    /// TODO
    async fn render_value(
        &self,
        context: &Rc<TemplateContext>,
    ) -> Result<serde_json::Value, RuntimeError> {
        match self {
            Template::Function(function) => {
                // TODO pass the program another way - doesn't belong in the
                // context
                let program = context.program.clone();
                // Serialize the profile as an object
                let profile = context
                    .current_profile()
                    .map(|profile| to_value(&profile.data).unwrap())
                    .unwrap_or_else(|| Value::Object(Object::new()));
                let env = Environment::stdlib()
                    .fork()
                    .module("slumber", module(context))
                    .build();
                let world = World::with_env(env, program);
                let value =
                    world.call_async(function.clone(), vec![profile]).await?;
                // Convert PS value back to JSON
                from_value(value).map_err(|_| todo!("map error"))
            }
            Template::Value(value) => Ok(value.clone()),
        }
    }
}

/// Build the `slumber` PetitScript module
fn module(context: &Rc<TemplateContext>) -> ModuleBuilder {
    // TODO explain
    fn with_ctx<Args, Out: 'static>(
        context: &Rc<TemplateContext>,
        f: impl 'static + Fn(Rc<TemplateContext>, Args) -> Out,
    ) -> impl 'static + Fn(Args) -> Out {
        let context = Rc::clone(context);
        move |args| f(context.clone(), args)
    }

    ModuleBuilder::new()
        .function("base64", functions::base64)
        // TODO enable stream fns
        // .function_async("command", functions::command)
        .function("env", functions::env)
        // .function_async("file", functions::file)
        .function_async("prompt", with_ctx(context, functions::prompt))
        .function_async("response", with_ctx(context, functions::response))
        .function_async(
            "responseHeader",
            with_ctx(context, functions::response_header),
        )
        .function_async("select", with_ctx(context, functions::select))
        .function("sensitive", with_ctx(context, functions::sensitive))
}

/// A little container struct for all the data that the user can access via
/// templating. Unfortunately this has to own all data so templating can be
/// deferred into a task (tokio requires `'static` for spawned tasks). If this
/// becomes a bottleneck, we can `Arc` some stuff.
///
/// One instance of this context applies to all renders in a group (a render
/// group is all the renders for a single request). It's important to use the
/// same context for an entire request so common profile fields can be cached
/// between components of the request.
///
/// This has two different implementations of [Context]: one for `Value` and
/// one for `ValueStream`. The former is used in most cases, where values are
/// eagerly evaluated. The latter is used when streams are supported.
#[derive(Debug)]
pub struct TemplateContext {
    /// TODO
    pub program: Program,
    /// Entire request collection
    pub collection: Arc<Collection>,
    /// ID of the profile whose data should be used for rendering. Generally
    /// the caller should check the ID is valid before passing it, to
    /// provide a better error to the user if not.
    pub selected_profile: Option<ProfileId>,
    /// An interface to allow accessing and sending HTTP chained requests
    pub http_provider: Box<dyn HttpProvider>,
    /// Additional profile key=value overrides passed directly from the user.
    /// These will be applied to both the root and triggered requests, which is
    /// why they are part of the context instead of
    /// [BuildOptions](super::http::BuildOptions).
    pub overrides: IndexMap<String, Value>,
    /// A conduit to ask the user questions
    pub prompter: Box<dyn Prompter>,
    /// Should sensitive values be shown normally or masked? Enabled for
    /// request renders, disabled for previews
    pub show_sensitive: bool,
    /// Directory in which to run file system operations. Should be the
    /// directory containing the collection file.
    pub root_dir: PathBuf,
}

impl TemplateContext {
    fn current_profile(&self) -> Option<&Profile> {
        self.selected_profile
            .as_ref()
            .and_then(|id| self.collection.profiles.get(id))
    }

    /// Get the most recent response for a profile+recipe pair. This will
    /// trigger the request if it is expired, and await the response
    async fn get_latest_response(
        &self,
        recipe_id: &RecipeId,
        trigger: RequestTrigger,
    ) -> Result<Arc<ResponseRecord>, FunctionError> {
        // First, make sure it's a valid recipe. Technically it's possible to
        // return a cached response for a recipe that's no longer in the
        // collection if it existed historically, but this is most likely a
        // mistake by the user. Return an error eagerly to make it easy to debug
        if self.collection.recipes.get_recipe(recipe_id).is_none() {
            return Err(FunctionError::RecipeUnknown {
                recipe_id: recipe_id.clone(),
            });
        }

        let exchange = match trigger {
            RequestTrigger::Never => self
                .get_latest_cached(recipe_id)
                .await?
                .ok_or(FunctionError::ResponseMissing)?,
            RequestTrigger::NoHistory => {
                // If a exchange is present in history, use that. If not, fetch
                if let Some(exchange) =
                    self.get_latest_cached(recipe_id).await?
                {
                    exchange
                } else {
                    self.send_request(recipe_id).await?
                }
            }
            RequestTrigger::Expire { duration } => {
                match self.get_latest_cached(recipe_id).await? {
                    Some(exchange)
                        if exchange.end_time + duration.inner()
                            >= Utc::now() =>
                    {
                        exchange
                    }
                    _ => self.send_request(recipe_id).await?,
                }
            }
            RequestTrigger::Always => self.send_request(recipe_id).await?,
        };

        Ok(exchange.response)
    }

    /// Get the most recent cached exchange for the given recipe
    async fn get_latest_cached(
        &self,
        recipe_id: &RecipeId,
    ) -> Result<Option<Exchange>, FunctionError> {
        self.http_provider
            .get_latest_request(self.selected_profile.as_ref(), recipe_id)
            .await
            .map_err(FunctionError::StoredRequest)
    }

    /// Send a request for the recipe and return the exchange
    async fn send_request(
        &self,
        recipe_id: &RecipeId,
    ) -> Result<Exchange, FunctionError> {
        // There are 3 different ways we can generate the build optoins:
        // 1. Default (enable all query params/headers)
        // 2. Load from UI state for both TUI and CLI
        // 3. Load from UI state for TUI, enable all for CLI
        // These all have their own issues:
        // 1. Triggered request doesn't necessarily match behavior if user
        //  were to execute the request themself
        // 2. CLI behavior is silently controlled by UI state
        // 3. TUI and CLI behavior may not match
        // All 3 options are unintuitive in some way, but 1 is the easiest
        // to implement so I'm going with that for now.
        let build_options = Default::default();

        self.http_provider
            .send_request(
                RequestSeed::new(recipe_id.clone(), build_options),
                self,
            )
            .await
            .map_err(|error| FunctionError::Trigger {
                recipe_id: recipe_id.clone(),
                error,
            })
    }
}

/// Initialize template context with an empty collection
#[cfg(any(test, feature = "test"))]
impl slumber_util::Factory for TemplateContext {
    fn factory((): ()) -> Self {
        Self::factory((IndexMap::new(), IndexMap::new()))
    }
}

/// Initialize template context with a selected profile
#[cfg(any(test, feature = "test"))]
impl slumber_util::Factory<Profile> for TemplateContext {
    fn factory(profile: Profile) -> Self {
        use crate::test_util::by_id;

        let profile_id = profile.id.clone();
        let collection = Collection {
            profiles: by_id([profile]),
            ..Collection::factory(())
        };
        TemplateContext {
            collection: collection.into(),
            selected_profile: Some(profile_id),
            ..TemplateContext::factory(())
        }
    }
}

/// Initialize template context with some profiles and recipes. The first
/// profile will be selected
#[cfg(any(test, feature = "test"))]
impl
    slumber_util::Factory<(
        IndexMap<ProfileId, Profile>,
        IndexMap<RecipeId, Recipe>,
    )> for TemplateContext
{
    fn factory(
        (profiles, recipes): (
            IndexMap<ProfileId, Profile>,
            IndexMap<RecipeId, Recipe>,
        ),
    ) -> Self {
        use crate::{
            database::CollectionDatabase,
            test_util::{TestHttpProvider, TestPrompter},
        };
        use slumber_util::test_data_dir;

        let selected_profile = profiles.first().map(|(id, _)| id.clone());
        Self {
            program: todo!(),
            collection: Collection {
                name: None,
                recipes: recipes.into(),
                profiles,
            }
            .into(),
            selected_profile,
            http_provider: Box::new(TestHttpProvider::new(
                CollectionDatabase::factory(()),
                None,
            )),
            overrides: IndexMap::new(),
            prompter: Box::<TestPrompter>::default(),
            root_dir: test_data_dir(),
            show_sensitive: true,
        }
    }
}

/// An abstraction that provides behavior for chained HTTP requests. This
/// enables fetching past requests and sending requests. The implementor is
/// responsible for providing the data store of the requests, and persisting
/// the sent request as appropriate.
#[async_trait(?Send)] // Native async fn isn't dyn-compatible
pub trait HttpProvider: Debug {
    /// Get the most recent request for a particular profile+recipe
    async fn get_latest_request(
        &self,
        profile_id: Option<&ProfileId>,
        recipe_id: &RecipeId,
    ) -> Result<Option<Exchange>, StoredRequestError>;

    /// Build and send a triggered HTTP request. The implementor may choose
    /// whether triggered requests can actually be sent, and whether the result
    /// should be persisted in the database.
    async fn send_request(
        &self,
        seed: RequestSeed,
        template_context: &TemplateContext,
    ) -> Result<Exchange, TriggeredRequestError>;
}

/// A prompter is a bridge between the user and the template engine. It enables
/// the template engine to request values from the user *during* the template
/// process. The implementor is responsible for deciding *how* to ask the user.
///
/// **Note:** The prompter has to be able to handle simultaneous prompt
/// requests. This happens if a template has multiple prompt values or if
/// multiple templates with prompts are being rendered simultaneously. The
/// implementor is responsible for queueing prompts to show to the user one at a
/// time.
#[async_trait(?Send)]
pub trait Prompter: Debug {
    /// Ask the user a textual question and wait for a response.
    ///
    /// Return `None` if there is no response, e.g. if the user closes the
    /// prompt without responding.
    async fn prompt_text(
        &self,
        message: String,
        default: Option<String>,
        sensitive: bool,
    ) -> Option<String>;

    /// Ask the user a multiple-choice question and wait for a response.
    ///
    /// Return `None` if there is no response, e.g. if the user closes the
    /// prompt without responding.
    async fn prompt_select(
        &self,
        message: String,
        options: Vec<SelectOption>,
        // TODO return any primitives
    ) -> Option<String>;
}

/// An entry in a `select()` list
#[derive(Clone, Debug, Display, Deserialize)]
#[display("{label}")]
pub struct SelectOption {
    /// Label to display to the user for this option
    pub label: String,
    /// Underlying value to return if this option is selected. This will be the
    /// same as the label if the input was a single string.
    // TODO accept any primitives
    pub value: String,
}

/// Metadata about the source of a [Stream](ValueStream::Stream). This helps
/// consumers present the stream to the user, e.g. in a template preview
#[derive(Clone, Debug, Display, PartialEq)]
pub enum StreamSource {
    /// Stream from a subprocess
    #[display("command `{}`", command.join(" "))]
    Command {
        /// Program + 0 or more arguments
        command: Vec<String>,
    },
    /// Data is being streamed from a file
    #[display("file {}", path.display())]
    File {
        /// **Absolute** path to the file
        path: PathBuf,
    },
    /// Stream is composed from a multi-chunk template where at least one of the
    /// inner chunks is a stream
    ///
    /// We toss the original source(s) because they aren't needed anywhere.
    Compound,
}

/// An error that can occur within a template function
#[derive(Debug, Error)]
pub enum FunctionError {
    /// Error decoding a base64 string
    #[error(transparent)]
    Base64Decode(#[from] base64::DecodeError),

    /// Error creating, spawning, or executing a subprocess
    #[error(
        "Executing command `{}`", iter::once(program).chain(arguments).format(" ")
    )]
    CommandInit {
        program: String,
        arguments: Vec<String>,
        #[source]
        error: io::Error,
    },

    /// Command exited with a non-zero status code
    #[error(
        "Command `{command}` exited with {status}",
        command = iter::once(program).chain(arguments).format(" "),
    )]
    CommandStatus {
        program: String,
        arguments: Vec<String>,
        status: ExitStatus,
    },

    /// User passed an empty command arrary
    #[error("Command must have at least one element")]
    CommandEmpty,

    /// Error opening/reading a file
    #[error("Reading file `{path}`")]
    File {
        path: PathBuf,
        #[source]
        error: io::Error,
    },

    /// Error decoding bytes as UTF-8
    #[error(transparent)]
    InvalidUtf8(#[from] std::string::FromUtf8Error),

    /// Never got a reply from the prompt channel. Do *not* store the
    /// `RecvError` here, because it provides useless extra output to the user.
    #[error("No reply from prompt")]
    PromptNoReply,

    /// Recipe for `response()`/`response_header()` is not in the collection
    #[error("Unknown recipe `{recipe_id}`")]
    RecipeUnknown { recipe_id: RecipeId },

    /// Recipe for `response()`/`response_header()` has no history
    #[error("No response available")]
    ResponseMissing,

    /// Specified header did not exist in the response
    #[error("Header `{header}` not in response")]
    ResponseMissingHeader { header: String },

    /// `select()` was given no options to display. There's no way for us to
    /// return a meaningful reply
    #[error("Select has no options")]
    SelectNoOptions,

    /// Never got a reply from the select channel. Do *not* store the
    /// `RecvError` here, because it provides useless extra output to the user.
    #[error("No reply from select")]
    SelectNoReply,

    /// An error occurred while pulling a previous request for a recipe. This
    /// error is generated by our code so we don't need any extra context.
    #[error(transparent)]
    StoredRequest(StoredRequestError),

    /// Something bad happened while triggering a request dependency
    #[error("Triggering upstream recipe `{recipe_id}`")]
    Trigger {
        recipe_id: RecipeId,
        #[source]
        error: TriggeredRequestError,
    },
}

impl From<FunctionError> for RuntimeErrorKind {
    fn from(error: FunctionError) -> Self {
        RuntimeErrorKind::other(error)
    }
}
