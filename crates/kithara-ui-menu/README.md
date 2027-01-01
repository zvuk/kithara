# kithara-ui-menu

Platform-independent `Menu` data keeps items in display order.
Items represent commands, checks, radios, submenus, headers and separators.
Consumers construct items directly and supply titles, icons, hints and enabled state.
Writes retain command ids and scope pairs.
Hosts present menus and dispatch the selected write once.
Applications resolve item state when a menu is requested.
