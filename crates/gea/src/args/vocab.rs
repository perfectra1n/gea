//! Value sets the server documents in prose but the specification does not enumerate.
//!
//! Each is an open enum, like the generated ones: the known values are offered to completion,
//! and anything else still reaches the server verbatim, because the flags these back have
//! always accepted any string and a newer instance may accept a value listed nowhere here. Parse
//! them with [`super::open_enum`].

gitea_model::open_enum! {
    /// A package registry type, as `GET /packages/{owner}?type=` takes it: the types Gitea
    /// implements today. `container` is the one most often mistyped, as `docker`.
    pub enum PackageType {
        "alpine" => Alpine,
        "arch" => Arch,
        "cargo" => Cargo,
        "chef" => Chef,
        "composer" => Composer,
        "conan" => Conan,
        "conda" => Conda,
        "container" => Container,
        "cran" => Cran,
        "debian" => Debian,
        "generic" => Generic,
        "go" => Go,
        "helm" => Helm,
        "maven" => Maven,
        "npm" => Npm,
        "nuget" => Nuget,
        "pub" => Pub,
        "pypi" => Pypi,
        "rpm" => Rpm,
        "rubygems" => Rubygems,
        "swift" => Swift,
        "vagrant" => Vagrant,
    }
    default = Generic;
}

gitea_model::open_enum! {
    /// How `GET /repos/search` orders repositories.
    pub enum RepoSort {
        "alpha" => Alpha,
        "created" => Created,
        "updated" => Updated,
        "size" => Size,
        "git_size" => GitSize,
        "lfs_size" => LfsSize,
        "stars" => Stars,
        "forks" => Forks,
        "id" => Id,
    }
    default = Alpha;
}

gitea_model::open_enum! {
    /// How `GET /repos/{owner}/{repo}/pulls` orders pull requests.
    pub enum PrSort {
        "oldest" => Oldest,
        "recentupdate" => RecentUpdate,
        "recentclose" => RecentClose,
        "leastupdate" => LeastUpdate,
        "mostcomment" => MostComment,
        "leastcomment" => LeastComment,
        "priority" => Priority,
    }
    default = RecentUpdate;
}

gitea_model::open_enum! {
    /// How `GET /admin/users` orders accounts.
    pub enum UserSort {
        "oldest" => Oldest,
        "newest" => Newest,
        "alphabetically" => Alphabetically,
        "reversealphabetically" => ReverseAlphabetically,
        "recentupdate" => RecentUpdate,
        "leastupdate" => LeastUpdate,
    }
    default = Alphabetically;
}

gitea_model::open_enum! {
    /// Whether an Actions runner is connected.
    pub enum RunnerStatus {
        "online" => Online,
        "offline" => Offline,
    }
    default = Offline;
}

gitea_model::open_enum! {
    /// How a webhook encodes its payload.
    pub enum HookContentType {
        "json" => Json,
        "form" => Form,
    }
    default = Json;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `container` is the registry type; `docker` is what people type. Sorted, so a list of
    /// them reads predictably.
    #[test]
    fn the_package_types_are_sorted_and_name_container() {
        assert!(PackageType::KNOWN.contains(&"container"));
        assert!(!PackageType::KNOWN.contains(&"docker"));
        let mut sorted = PackageType::KNOWN.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, PackageType::KNOWN);
    }

    /// An unknown value survives verbatim, so it reaches the server exactly as typed.
    #[test]
    fn an_unknown_value_round_trips() {
        assert_eq!(PackageType::from("Cargo").as_str(), "Cargo");
        assert_eq!(RunnerStatus::from("idle").as_str(), "idle");
        assert_eq!(RepoSort::from("stars"), RepoSort::Stars);
    }
}
