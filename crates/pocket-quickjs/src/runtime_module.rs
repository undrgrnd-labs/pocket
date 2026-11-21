use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use llrt_modules::package::resolver::PackageResolver;
use pocket_abi::lock;
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::{Ctx, Error, Module, Result};

#[derive(Debug, Clone)]
pub(crate) struct Definition {
  pub(crate) source: String,
  pub(crate) resolves_from: String,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Defined(Arc<Mutex<BTreeMap<String, Definition>>>);

impl Defined {
  pub(crate) fn define(&self, name: &str, definition: Definition) {
    lock(&self.0).insert(name.to_owned(), definition);
  }

  fn contains(&self, name: &str) -> bool {
    lock(&self.0).contains_key(name)
  }

  fn get(&self, name: &str) -> Option<Definition> {
    lock(&self.0).get(name).cloned()
  }
}

#[derive(Debug)]
pub(crate) struct DefinedResolver(pub(crate) Defined);

impl Resolver for DefinedResolver {
  fn resolve<'js>(
    &mut self,
    ctx: &Ctx<'js>,
    base: &str,
    name: &str,
    attributes: Option<ImportAttributes<'js>>,
  ) -> Result<String> {
    if self.0.contains(name) {
      return Ok(name.to_owned());
    }

    let Some(definition) = self.0.get(base) else {
      return Err(Error::new_resolving(base, name));
    };

    PackageResolver.resolve(ctx, &definition.resolves_from, name, attributes)
  }
}

#[derive(Debug)]
pub(crate) struct DefinedLoader(pub(crate) Defined);

impl Loader for DefinedLoader {
  fn load<'js>(
    &mut self,
    ctx: &Ctx<'js>,
    name: &str,
    _attributes: Option<ImportAttributes<'js>>,
  ) -> Result<Module<'js>> {
    match self.0.get(name) {
      Some(definition) => Module::declare(ctx.clone(), name, definition.source),
      None => Err(Error::new_loading(name)),
    }
  }
}
